# ipython performance work — reproducible results

Worktree: `/home/lancelot/.local/share/opencode/worktree/b2142c/ipython-perf`
Base commit: `40b5eb1f7` (release profile already optimized; untouched).

## Commands used

```sh
# ACP E2E latency, real release binary
python3 /tmp/opencode/measure_ipython.py "$PWD/target/release/unharnessed" 10
python3 /tmp/opencode/measure_ipython.py "$PWD/target/release/unharnessed" 10 \
  'r = await bash("echo hi"); print(r.output.strip())'

# RSS
python3 /tmp/opencode/measure_ram.py "$PWD/target/release/unharnessed"

# Kernel-only roundtrip (venv outside the worktree, sources from this checkout)
cd unharnessed-runtime
/tmp/opencode/uh-py-venv/bin/python - <<'PY'
import json, os, statistics, subprocess, sys, time
p = subprocess.Popen([sys.executable, "-m", "rlm.repl"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, text=True, env=dict(os.environ, PYTHONPATH="src"),
                     stderr=subprocess.DEVNULL)
read = lambda: json.loads(p.stdout.readline())
read()  # ready
def run(label, code, n=10):
    times = []
    for i in range(n):
        rid = f"{label}-{i}"
        t = time.perf_counter()
        p.stdin.write(json.dumps({"type": "execute", "id": rid, "code": code}) + "\n")
        p.stdin.flush()
        while True:
            e = read()
            if e.get("event") == "host_request":
                p.stdin.write(json.dumps({"type": "host_reply", "id": e["id"],
                                          "data": {"status": "ok", "result": {}}}) + "\n")
                p.stdin.flush()
            if e.get("event") == "done" and e.get("id") == rid:
                break
        times.append((time.perf_counter() - t) * 1000)
    print(f"{label}: avg={statistics.mean(times):.2f} ms min={min(times):.2f} ms", flush=True)
run("pass", "pass")
run("emit129k", "from rlm.repl import emit\nemit({'text/plain': 'x' * 129000})")
run("hostreq129k", "from rlm.repl import host_request\nr = await host_request({'type':'demo','blob':'x' * 129000})")
p.kill()
PY

# Regression suites
cargo test --release --locked -p uh-cli --test acp_mode_e2e
cd unharnessed-runtime && PYTHONPATH=src /tmp/opencode/uh-py-venv/bin/python -m unittest discover -s test
cargo clippy --workspace --all-targets -- -D warnings
```

The Python venv at `/tmp/opencode/uh-py-venv` was created with
`uv venv /tmp/opencode/uh-py-venv --python 3.13` and
`uv pip install --python /tmp/opencode/uh-py-venv/bin/python 'mcp>=2,<3' tyro dill`.
It is outside the worktree; the runtime sources come from this worktree via `PYTHONPATH=src`.

## Before (base commit 40b5eb1f7)

### Kernel-only roundtrip

First sample (during the initial release build, noisy):

```
pass: avg=2.67 ms min=0.91 ms
emit129k: avg=6.39 ms min=2.87 ms
hostreq129k: avg=4.44 ms min=3.02 ms
```

Two samples after the build settled (20 rounds each):

```
pass:      avg=3.32 / 1.49 ms  median=2.12 / 1.41 ms  min=1.15 / 1.19 ms
emit129k:  avg=13.20 / 6.26 ms median=11.97 / 6.75 ms min=7.90 / 3.26 ms
hostreq129k: avg=9.74 / 8.92 ms median=8.83 / 8.62 ms min=3.44 / 3.71 ms
```

The machine is noisy (same code, 2x spread between samples); the payload
roundtrips are consistently several ms above `pass`, which is where the
double `json.dumps` shows up.

### Python regression suite (296 tests)

```
FAILED (failures=4)
FAIL: test_journal_configured_but_unwritable_kills_child_and_raises (test_bash.BashTest...)
FAIL: test_journal_short_write_rejects_when_configured (test_bash.BashTest...)
FAIL: test_missing_start_id_rejects_when_configured (test_bash.BashTest...)
FAIL: test_undelivered_kill_leaves_journal_record_active (test_bash.BashTest...)
```

These four failures are pre-existing in `test_bash.py` (running as root makes
"unwritable directory" fixtures writable, and the journal timing fixture is
flaky in this container). `bash.py` is out of scope; no test was edited.

### ACP E2E (release binary)

```
$ python3 /tmp/opencode/measure_ipython.py "$PWD/target/release/unharnessed" 10
home: /tmp/opencode/uh-ipy-lltn_xau
code='pass'
prompt ms: 11247, 53, 33, 35, 46, 46, 51, 57, 57, 48
first=11247 ms | steady avg=47 ms | min=33 ms

$ python3 /tmp/opencode/measure_ipython.py "$PWD/target/release/unharnessed" 10 'r = await bash("echo hi"); print(r.output.strip())'
home: /tmp/opencode/uh-ipy-y2y_g3h0
code='r = await bash("echo hi"); print(r.output.strip())'
prompt ms: 13159, 58, 46, 31, 43, 44, 50, 60, 69, 54
first=13159 ms | steady avg=51 ms | min=31 ms

$ python3 /tmp/opencode/measure_ram.py "$PWD/target/release/unharnessed"
prompt wall: 11628 ms
peak RSS (agent+kernel): 184.2 MiB
final RSS detail: agent=37.4 MiB, pid 2558002=0.0 MiB
samples: 120
```

The ~11–13 s first call is the kernel venv bootstrap (uv install); the
steady-state prompt latency is what the protocol path can influence.

## Failure modes analysed before each change

1. **Serialize a `data` payload once (`repl.py`).** The old code validated with
   `json.dumps(data, allow_nan=False)` and then `_send` serialized the whole
   event again. Reusing the validated string verbatim keeps the exact cap
   semantics (default separators, character count) and the exact `ValueError`
   for NaN/non-serializable values. Failure modes: (a) key order changes —
   build the frame as `{"event":...,"id":...}` prefix plus the payload, so
   `data` stays last; (b) a second writer interleaving a frame — still one
   locked `os.write` for the whole frame; (c) payload mutation between
   validation and send — inherent in the old code too; (d) tests comparing raw
   bytes — tests parse JSON only.
2. **Cap bash activity frames (`repl.py`).** `json.dumps(frame)` was called
   twice per trimming iteration, and `_send` called it a third time. Keeping a
   single encoded string and updating its length after each mutation avoids
   all three. Failure modes: (a) wrong trim length leaves a >16 KiB frame and
   poisons the host's protocol reader — re-dump after every mutation and use
   that exact length; (b) wrong row evicted — keep the original
   first-non-running-else-first victim rule; (c) non-string `tail` / non-list
   `activities` — keep the original no-op paths; (d) the final frame must still
   be one atomic write.
3. **Rust request framing (`protocol.rs`, `execution.rs`, `requests.rs`).**
   `Request::to_json` builds a `serde_json::Value` and the writer serializes it.
   Failure modes: (a) changed field order/names — match `json!` insertion
   order exactly (`type`, payload fields, `id`); (b) changed escaping for
   strings/code — delegate each value to `serde_json`; (c) aborted/short
   writes and the select race between write completion and early settle —
   keep the existing write task and error precedence, only change how bytes
   are produced; (d) `to_json` is covered by an existing unit test and must
   remain available.
4. **Startup reader (`startup.rs`).** Already uses 64 KiB chunks and a single
   `drain`; no further change planned, only a guard against regressions.

## Cargo rules correction (mid-task)

Halfway through, the user asked to follow `~/.cargo/cargo-build-rules.md` strictly.
Before that correction I had already run one `cargo build --release --locked -p uh-cli`
(to obtain the baseline binary) and two `cargo test --release --locked -p uh-cli --test
acp_mode_e2e`. No further release builds or release tests were run. After the
correction, iteration used `cargo check -p uh-core`, tests used
`cargo test -p uh-core --lib -- --nocapture` and
`cargo test -p uh-cli --test acp_mode_e2e` (debug binary), and clippy used
`cargo clippy -p uh-core --all-targets -- -D warnings` — one cargo command at a
time, `cargo` from `PATH`, no `--workspace`. The release binary used in the
E2E latency scripts below therefore contains the base-commit Rust code; it
picks up runtime Python changes from the worktree through the runtime-source
hash (fresh kernel venv per home).

Since the zram `/tmp` filled up, all later test/E2E commands exported
`TMPDIR=/home/lancelot/.cache/uh-tmp`.

## Changes and per-change verification

### 1. One serialization for `emit()` / `host_request()` payloads

`652250f11 The runtime serializes a display or host payload only once`

`_check_payload` became `_serialize_payload`, returning the validated JSON
string; `_send_with_payload` inserts it verbatim after the `event`/`id` head
and reuses `_write_frame`. Cap semantics (`json.dumps` default separators and
character count), NaN validation, frame key order and the single locked write
are unchanged.

Interleaved A/B (25 rounds per variant per sample, fresh repl processes for
both source trees; pristine tree at `/tmp/opencode/uh-py-baseline/src`):

```
sample 1:
pass:        before median=1.35ms after median=0.92ms
emit129k:    before median=5.46ms after median=4.94ms
hostreq129k: before median=7.67ms after median=7.21ms

sample 2:
emit129k:    before median=5.45ms after median=2.91ms
hostreq129k: before median=7.47ms after median=5.72ms
```

The machine is very noisy, but both samples put the payload roundtrips faster
after the change (~0.5–2.5 ms). The `pass` difference is not attributed to this
change (that code path was untouched).

Verification: full Python suite (`296` tests) — the same three pre-existing
`test_bash.py` root/journal failures plus timing flakes that also occur on the
pristine tree; no `test_repl.py` failure attributable to the change. ACP E2E
`21 passed`.

### 2. One serialization per capped bash activity frame

`7d0a9e0b6 The runtime serializes each capped bash activity frame once`

`_cap_bash_activity_frame` now keeps the encoded frame and its length, re-dumps
only after an actual mutation, and returns the bytes to send; `_handle_bash_activity`
writes them directly. The trim rule (escaping-aware tail trimming,
first-non-running row eviction, oversized-metadata fallback) is unchanged.

Interleaved A/B, 30 `bash_activity` tail requests against a 20 000-NUL-character
bash tail:

```
before: median=2.54 ms avg=2.72 ms
after:  median=2.37 ms avg=2.86 ms
tail_len=2718, serialized frame=16320 chars, ends with "AAAAAAAA": both
tails identical: True
```

The gain is ~0.2 ms on the median, i.e. within noise; the file read and the
reader thread dominate. Correctness is exact (identical tails, frame still
under 16 KiB).

Verification: five targeted tests (bash activity protocol + three wire-cap
tests) passed. Full Python suite: only the pre-existing bash failures and a
timing-flaky `test_as_completed_outside_creating_cell_keeps_one_bash_completion`
(which passes in isolation; it also flakes on the pristine tree).

### 3. Request frames without a `Value`

`ed42408ba The kernel writes each request frame without building a JSON Value`

`Request::to_frame(id)` serializes fields directly into the output buffer in
the exact order of `to_json` + `frame["id"]`, and `enqueue_request` uses it for
executes (no `Value`, no clone of the cell code or host payload). `to_json`
remains for callers/tests.

Verification:
- Added parity test `request_frame_matches_value_serialization` covering all
  eight request variants including escaped/unicode strings; it passes.
- `cargo check -p uh-core`: clean.
- `cargo test -p uh-core --lib -- --nocapture`: `724 passed; 0 failed; 3 ignored`.
- `cargo clippy -p uh-core --all-targets -- -D warnings`: clean.
- `cargo test -p uh-cli --test acp_mode_e2e`: `21 passed; 0 failed` (debug binary). Final run with `TMPDIR=/home/lancelot/.cache/uh-tmp` exited 0 (`21 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s`).
- ACP E2E with the debug binary after the change:
  `prompt ms: 13310, 80, 57, 79, 57` — functional, not a perf comparison.

No release binary was rebuilt for this change, so the release-binary latency
numbers below do **not** include it. No performance number is claimed for the
Rust change.

## After (release binary, base Rust + the two Python changes)

Same zram home layout as the baseline (unlike an exploratory run with the
home on the SD card, where steady prompts jumped to ~395 ms from disk I/O, not
from the code):

```
$ TMPDIR=/home/lancelot/.cache/uh-tmp python3 /tmp/opencode/measure_ipython.py "$PWD/target/release/unharnessed" 10
home: /tmp/opencode/uh-ipy-gba35a7_
code='pass'
prompt ms: 12332, 36, 41, 38, 40, 41, 45, 42, 40, 35
first=12332 ms | steady avg=40 ms | min=35 ms

$ TMPDIR=/home/lancelot/.cache/uh-tmp UH_IPY_HOME=/tmp/opencode/uh-ipy-after2 python3 /tmp/opencode/measure_ipython.py "$PWD/target/release/unharnessed" 10
home: /tmp/opencode/uh-ipy-after2
code='pass'
prompt ms: 10141, 36, 32, 41, 41, 43, 42, 48, 43, 47
first=10141 ms | steady avg=42 ms | min=32 ms
```

Baseline was `steady avg=47 ms | min=33 ms` on one sample. The 5–7 ms
difference is suggestive but within this machine's run-to-run variance; I do
not claim a measured E2E win. The reliable measurements are the interleaved
kernel-only A/B runs above.

All temporary E2E homes I created (`/tmp/opencode/uh-ipy-*`,
`/home/lancelot/.cache/uh-tmp/uh-ipy-after1`) were removed after use. The
pristine baseline copy (`/tmp/opencode/uh-py-baseline`) and the test venv
(`/tmp/opencode/uh-py-venv`) were removed at the end too; the commands above
recreate them.

## Not improved, and why

- `startup.rs` stdout reader: already does 64 KiB reads and one `drain` per
  chunk; no remaining copy worth changing, left untouched to avoid regression.
- `execution.rs` write/flush under the stdin mutex: frames must stay one
  atomic write. Batching result+done (or merging writes from other threads)
  would reorder background events and can tear the JSON-lines protocol, so I
  did not change it. `write_line(&Value)` still serializes side-request
  frames; those are rare relative to cell executes.
- Kernel boot (~100 ms of Python imports) and `bash.py` are outside the
  allowed perimeter.
- Most of the ~35–47 ms steady prompt latency lives outside this perimeter
  (ACP session engine, provider turn, tool dispatch): a Python cell alone is
  ~1 ms and two fake-provider requests are ~1–1.6 ms each. Nothing in scope
  can remove that bulk.
