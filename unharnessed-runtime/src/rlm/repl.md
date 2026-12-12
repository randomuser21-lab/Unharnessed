# REPL runtime protocol

`python -m rlm.repl` starts a CPython REPL runtime (Python 3.11+) that executes
code cells in one persistent `__main__` namespace on a single asyncio event
loop. The wire format is newline-delimited JSON: one object per line, UTF-8, no
other framing. The current protocol version is `3`; the runtime announces it in
the `ready` event.

## Channels

- Requests arrive on fd 0 (stdin).
- Events leave on a private dup of the original fd 1, made before anything else
  runs. Every frame is one locked write sequence, so frames never interleave.
- Python-level writes through `sys.stdout`/`sys.stderr` are intercepted at
  write time, tagged with the writing context's cell id, and shipped straight
  to the protocol.
- fds 1 and 2 are redirected into pipes at startup; pump threads read them and
  ship the bytes as `stdout`/`stderr` events with `id: null` — raw fd bytes
  (`os.write`, `sys.stdout.buffer.write`, C extensions, subprocesses) are never
  attributed to a cell.
  Neither channel can corrupt protocol framing. Ordering is preserved within
  each channel, not across them.
- fd 0 is rebound to `/dev/null` after the reader thread takes it, so user
  `input()` sees EOF instead of consuming protocol frames.

## Wire encoding

Frames are UTF-8 JSON objects, one per line. The runtime serializes its event
frames compactly (no spaces after `,` or `:`), except the `data` payload of
`display` and `host_request` events, which is serialized separately with
Python's default separators (`", "` and `": "`) and shipped verbatim. The host
may format requests freely; the runtime parses any valid JSON.

## Requests

| Request | Fields |
|---|---|
| `execute` | `{"type":"execute","id":str,"code":str}` |
| `interrupt` | `{"type":"interrupt","id"?:str}` — no reply |
| `host_reply` | `{"type":"host_reply","id":str,"data":{"status":"ok","result":{...}}}` or an error envelope — no reply |
| `snapshot` | `{"type":"snapshot","id":str,"path":str,"manifest_path":str,"max_bytes"?:int,"max_variable_bytes"?:int,"prune_oversized"?:bool}` |
| `restore` | `{"type":"restore","id":str,"path":str,"max_bytes"?:int,"max_variable_bytes"?:int,"replace"?:bool}` |
| `list_names` | `{"type":"list_names","id":str}` |
| `mcp_status` | `{"type":"mcp_status","id":str,"servers":[str,...],"timeout_ms"?:number}` — host-side view query: per-server tool listing (opens each server on demand). At most 8 servers are listed (the rest of the list is ignored), `timeout_ms` is clamped to 1 ms–60 s per server (default 10 s), and the whole request is bounded by a 120 s deadline; the `done` frame carries `connections: [{server, tools: [{name, description}] | null, error: str | null}]` |
| `bash_activity` | `{"type":"bash_activity","id":str,"action":"list"|"tail"|"kill"|"kill_all","activityId"?:str,"lines"?:int}` — out-of-band even during a running cell; tail lines 1–200 (default 50), every response capped at 16 KiB; `id` and `activityId` are limited to 256 characters; opaque IDs resolve only against this kernel’s handles |
| `task_activity` | `{"type":"task_activity","id":str,"action":"list"|"cancel"|"kill_all","target"?:str}` — out-of-band even during a running cell; `target` is required for `cancel`; `id` and `target` are limited to 256 characters |
| `variables` | `{"type":"variables","id":str}` — out-of-band; the `done` frame carries `variables`, one row per user-defined name |
| `variable_preview` | `{"type":"variable_preview","id":str,"name":str}` — out-of-band; the `done` frame carries `preview`, `style` (`"text"` or `"code"`) and `truncated`; `id` and `name` are limited to 256 characters |
| `shutdown` | `{"type":"shutdown","id"?:str}` |

Requests other than `interrupt`, `host_reply`, `bash_activity`,
`task_activity`, `variables`, and `variable_preview` run strictly in order, one
at a time. The out-of-band requests bypass the cell FIFO so they answer even
while a cell (or a detached task holding the loop) runs. A malformed line
produces `{"event":"error","id":null,"ename":"ProtocolError",...}` and the
runtime keeps serving. Closing stdin is an EOF shutdown: like `shutdown`, but
the runtime first flushes a final best-effort snapshot (see `Shutdown`).

## Events

- `{"event":"ready","protocol":3,"python":"3.12.4"}` — sent once at startup;
  the handshake. `python` is the running interpreter's version (`3.11+`). No
  banner precedes it.
- `{"event":"stdout"|"stderr","id":str|null,"text":str}` — captured output.
  `id` is the cell whose Python execution context performed the write; asyncio
  tasks inherit the spawning cell's id (even after that cell finished). `null`
  for user threads, raw fd writes (`os.write`, C extensions, subprocesses),
  and anything else without provable ownership — bytes read from the fd pipes
  are never attributed to a cell. A Python-level write ships at most 64 Ki
  characters per frame; a larger write arrives as multiple events in order.
- `{"event":"result","id":str,"text":str}` — `repr` of the cell's trailing
  expression when the body ends in an expression whose value is not `None`.
  The value is also bound to `_` in the namespace. The `repr` content is capped
  at 1,048,576 characters; a longer `repr` is truncated to the cap and a trailing
  truncation marker is appended after it, so the total `text` can exceed the cap
  by the marker's length.
- `{"event":"display","id":str|null,"data":{mime:payload,...}}` — one dict of
  MIME type to JSON payload, shipped verbatim from `emit()`. A payload whose
  JSON encoding exceeds 16 Mi characters is refused: `emit()` raises
  `ValueError` in the calling cell. `id` rides task
  context: an asyncio task spawned by a cell keeps that cell's id even after
  the cell finishes; user threads emit `null`.
- `{"event":"host_request","id":str,"data":{...}}` — one typed request from
  runtime code to the host; the host answers with a `host_reply` request
  carrying the same id. `data` is subject to the same encoding cap as a
  `display` payload: `host_request()` raises `ValueError` in the calling cell
  instead of sending an oversized request.
- `{"event":"error","id":str|null,"ename":str,"evalue":str,"traceback":[str,...]}`
  — `evalue` and each `traceback` entry are capped like `result` text (same
  cap, same trailing marker).
- `{"event":"done","id":str,"status":"ok"|"error"}` — exactly one per id'd
  request, always after all of that request's other events. A snapshot `done`
  adds `saved`, `skipped`, `pruned`, `bytes`, and `background` (a task, loop
  callback or thread a cell started may still change the namespace, so the
  host must not reuse this snapshot later); a restore `done` adds `restored`,
  `failed`; a `list_names` `done` adds `names`; an `mcp_status` `done` adds
  `connections`; a failed snapshot/restore adds `reason`. An `execute` `done`
  also carries an optional `resource` object when `UH_RESOURCE_STATS=1` (see
  the `Resource stats` section below).
  Bash activity `done` carries `activities` (list), or `activityId` plus `tail`
  (tail), or `activityId` plus `killed` (kill), or `killed` (kill_all, an
  integer count); `status:"error"` with `reason` on an unknown ID or invalid
  action. A list row is
  `{id, command, pid, startedAt, durationMs, status: "running"|"finished", exitCode, background, killed}`.
  Finished rows are retained for the latest 64 completions within a live
  kernel only; restart invalidates all IDs. Neither action accepts a PID.
  Task activity `done` carries `background` (list) for `list`, `cancelled`
  (bool) for `cancel`, and `cancelled` (the list of stopped IDs) for
  `kill_all`. A background row is
  `{id, kind: "task"|"thread"|"bash", state, createdByCell, detached, cancellable}`,
  and a bash row also carries `command`; threads report `cancellable: false`.
  A `variables` `done` carries `variables`, rows of `{name, type, rev}` plus
  `value`, `signature`, or `len`+`unit`, and `shape`+`dtype` for array/frame
  types, in creation order and capped at 200 rows. A `variable_preview` `done`
  carries `preview`, `style` and `truncated`; it is refused (`status:"error"`
  with a `reason`) while a cell runs (`busy`), for an unknown variable, or when
  the value cannot be shown within 2 s.
  Restoring a missing file reports `status:"ok"` with empty
  `restored`/`failed` lists and `reason:"snapshot not found"`.

Before a cell's `done`, the runtime drains both channels: tagged Python-level
writes ship synchronously from the writing thread, and the fd pipes are fenced
with a marker byte sequence awaited in the pumps, so every byte the cell wrote
synchronously — including direct fd writes — precedes its `done`. Ordering
between a cell's Python-level writes and its raw fd writes is not guaranteed
(two channels).

## Errors

Protocol errors are answered with
`{"event":"error","id":null,"ename":"ProtocolError","evalue":str,"traceback":[]}`
and no `done`: a malformed line, a non-object request, an unknown `type`,
missing or mistyped required fields, an unknown action, oversized IDs, or a
duplicate in-flight request ID. The runtime keeps serving.

A handler failure is reported differently. A queued request gets an `error`
event under its own ID followed by `done` with `status:"error"`
(snapshot/restore add a `reason`). Out-of-band requests (`bash_activity`,
`task_activity`, `variables`, `variable_preview`) answer with `done`
`status:"error"` and a `reason` only. A cell's own exception is reported
through its `execute` ID as an `error` event followed by `done`
`status:"error"`, and the kernel keeps serving.

## Resource stats (opt-in)

`UH_RESOURCE_STATS=1` enables dependency-free resource sampling. It is opt-in,
off by default, and a no-op when unset. On the kernel side, an `execute` `done`
may then include a `resource` object with `rss_peak_kib` (peak resident set
size, KiB), `cpu_self_s` (user + system CPU time in the REPL process) and
`cpu_children_s` (the same for its child processes). The host relays that block
to stderr (`UH_RESOURCE kernel ...`) but otherwise ignores it. On the host side,
RSS and cumulative CPU ticks are sampled at run boundaries (`turn_start` /
`turn_end`) to stderr (`UH_RESOURCE agent ...`) on Linux. These lines are
diagnostic only: no protocol field or functional behavior depends on them.

## Execution

Cells compile with `PyCF_ALLOW_TOP_LEVEL_AWAIT` and run as tasks on the
persistent event loop, so `await` works at top level and background tasks
created by a cell keep running between cells. Each cell's source is registered
in `linecache` under `<cell-N>`, so tracebacks show the offending source line.
Tracebacks are plain `traceback` formatting with the runtime's own frames
stripped, keeping cell and library frames; no colors, no decoration.

`UH_CELL_CPU_BUDGET_S` (seconds, default `0` = disabled) bounds a cell's CPU
use: when set, the runtime arms `ITIMER_VIRTUAL` for each execute and routes
`SIGVTALRM` through the interrupt path, so an over-budget cell ends with a
`KeyboardInterrupt` error and `done` `status:"error"` while the kernel keeps
serving. The timer counts process CPU across all threads, excludes time spent
sleeping, and is disarmed when the cell finishes. It requires
`setitimer`/`SIGVTALRM` (POSIX).

## Interrupt

`{"type":"interrupt"}` raises `KeyboardInterrupt` in the running cell. Without
an `id` the interrupt applies to the running request, or — when none is running
yet — to the next queued one; with an `id` it applies to that request only.
An interrupt that arrives before its request starts executing is parked and
delivered the moment the request becomes active, so `execute` + `interrupt`
written back-to-back still interrupts the cell. A request stays
interrupt-targetable until its `done` event is emitted: this covers the
post-run trailing-expression `repr` and output drain. Interrupts for finished
or unknown requests are dropped.

Delivery: the reader thread sends SIGINT to the main thread (also the loop
thread); the handler asks asyncio which task's step the signal interrupted.

- The active cell's own task is mid-step (sync bytecode such as a `time.sleep`
  loop, or a blocking syscall such as `selectors.select()` woken by EINTR):
  the handler raises `KeyboardInterrupt` directly and it propagates out of the
  cell task.
- The loop is idle in `select()` (the cell is suspended at an `await`) or a
  different task — a background task or the runtime itself — is mid-step:
  raising there would land in the wrong context, so the handler cancels the
  active cell task and the runtime reports the cancellation as a
  `KeyboardInterrupt`. When the mid-step task is a background task, the
  handler also raises `KeyboardInterrupt` into it: a background task blocked
  in synchronous code occupies the only thread, so it receives the
  `KeyboardInterrupt` (and dies with it) to unblock the loop and let the
  cancel take effect. Limitation: the interrupt lands at the await point as a
  cancellation, so user code catching `KeyboardInterrupt` around an `await`
  does not intercept it.

Both paths end with an `error` event (`ename` `KeyboardInterrupt`) and
`done` with `status:"error"`; the runtime keeps serving. When nothing is
running or queued, SIGINT and interrupt requests are ignored.

## Display bridge

`from rlm.repl import emit` inside a cell (or any user thread) ships a
`display` event. `emit(data)` takes one non-empty dict keyed by MIME type
strings; the dict is forwarded verbatim as the event's `data`.

## Host bridge

`await rlm.repl.host_request(data)` ships a `host_request` event with a
runtime-minted id and awaits the matching `host_reply`, returning its `data`
dict verbatim. Replies are routed on the reader thread like `interrupt` —
never through the request queue, since the awaiting cell is itself the
in-flight execute. Replies for unknown ids, or for a request whose awaiting
cell was cancelled, are dropped. `rlm.repl.is_active()` reports whether the
process is serving the protocol (importing the module does not count).

## Background work

`rlm.repl.background(action, target=None)` inspects or stops work a cell left
running after its `done`: `list` returns rows with IDs usable by `cancel`;
`cancel` takes one such ID; `kill_all` cancels every cell-spawned task and
stops every running bash handle. Threads expose their state but cannot be
killed cooperatively, so they are reported with `cancellable: false` and never
claimed as stopped. The `task_activity` request is the out-of-band wire form of
the same API.

## Snapshot / restore

`snapshot` serializes the user namespace one name at a time with `dill`
(recurse mode), or with `cloudpickle` for large builtin containers of atoms:
`_`-prefixed names and
`{rlm, mcp, bash, bg, asyncio, In, Out, get_ipython, exit, quit, open}` are
always skipped; a name whose pickle exceeds `max_variable_bytes` or would push
the total over `max_bytes` is skipped and reported (`skipped` rows are
`{name, reason}`). With `prune_oversized`,
only names exceeding the per-variable cap (`max_variable_bytes`) are also
deleted from the namespace and listed in `pruned`; names skipped for the
aggregate `max_bytes` cap are reported in `skipped` but kept in the namespace.

The payload is framed: the magic line `UNHARNESSED-KERNEL-SNAPSHOT-V1`,
followed by records `[4-byte little-endian name length][name UTF-8][8-byte
little-endian blob length][blob]`. Each blob starts with a one-byte codec tag:
`c` (cloudpickle) or `d` (dill); an untagged blob is a legacy dill pickle. The
defaults are `max_bytes` = 256 MiB (aggregate) and `max_variable_bytes` = 16
MiB (per variable). The payload is written atomically (tmp file +
`os.replace`) and a JSON manifest (`version`, `savedNames`, `skipped`,
`pruned`, `bytes`, `pythonVersion`, `timestamp`) is written to
`manifest_path`; `path` and `manifest_path` must differ after symlink
resolution. A manifest write failure fails the snapshot (and nothing is
pruned).

`restore` reads the payload under the same caps (`max_bytes` /
`max_variable_bytes` bound each record read, defaulting to the snapshot
defaults) and revives each name independently; a file without the magic is
treated as one legacy dill-pickled dict. A missing file yields an ok empty
restore with `reason:"snapshot not found"`, a corrupt or truncated file fails
with a `reason`, and per-name failures are listed in `failed` as
`{name, reason}` rows. Names `In`,
`Out`, and `get_ipython` in a payload are never restored; the injected surface
and `_`-prefixed names are preserved. `dill` is imported lazily; when
unavailable, snapshot and restore fail with `status:"error"` and a `reason`.

`replace` (bool, default `true` when the field is absent) selects how the
restored names are applied. With `replace: true` (rewind/fork) user-defined
names absent from the snapshot are dropped first, so the namespace matches the
snapshot exactly and a new session cannot inherit a prior session's phantom
variables. With `replace: false` (startup/repair) the restore merges: restored
names overwrite existing ones and names created since the snapshot survive. The
Rust manager always sends the field explicitly.

`list_names` replies with `done` carrying `names`: the sorted user-defined
top-level names under the same filter the snapshot applies.

## Shutdown

`shutdown` (or stdin EOF) closes MCP children, kills live `rlm.bash` child
process groups, replies `done` (when the request carried an id), stops the
loop, and exits 0. EOF additionally flushes the current namespace to the
last committed snapshot target (best effort, atomically staged, and only when
this process already committed a snapshot) so a host that died without a
graceful dispose loses nothing after its last debounced snapshot; an explicit
`shutdown` does not, because the host is expected to have flushed its own
final snapshot first. Both fail pending `host_request` calls.

## Owner watchdog

A daemon thread watches the process that owns the kernel
(`UNHARNESSED_KERNEL_OWNER_PID`, defaulting to the parent at startup). When
that process disappears, the watchdog kills the live bash handles and
terminates the runtime with `os._exit(1)` from the watchdog thread itself, so
a synchronous cell monopolizing the loop cannot delay it. This is the backstop
for a host crash; a graceful host sends `shutdown`.
