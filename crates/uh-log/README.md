# uh-log

The process-wide diagnostic log: one JSONL sink every crate writes to through
`tracing`.

## Scope

- `init_with_agent_dir` / `init_in`: install the subscriber once per process
  (the `unharnessed` binary calls it before reading its arguments).
- `<agentDir>/logs/harness.jsonl`: one JSON object per event, rotated at
  20 MiB to `harness.jsonl.1` (newest) .. `harness.jsonl.5` (oldest);
  `UNHARNESSED_LOG_MAX_BYTES` sets the cap and `UNHARNESSED_LOG_KEEP` the
  archive count. Reserved keys: `ts`, `level`, `target`, `msg` (only when the
  event has a message; the raw `message` key is folded into it), `pid`,
  `file`, `line`; the event's own fields follow. Span ends carry `ts`,
  `event: "span_end"`, `name`, `duration_ms` and the span's fields.
- `UNHARNESSED_LOG`: `off`, `error`, `warn`, `info` (default), `debug`,
  `trace`, or a directive list (`info,uh_core::session_engine=debug`, longest target
  prefix wins, last directive for a target wins). A directive is rejected and
  reported in the log when it cannot be used. `UNHARNESSED_LOG_DIR`: the log
  directory instead of `<agentDir>/logs`.
- `log_path`: the file the process writes to, `None` when logging is off or
  another subscriber already owns the global default.

## Non-goals

No stderr or terminal output (the terminal UI owns the terminal), no log
rotation beyond the numbered archives above, no per-token or per-frame events,
no network or remote sink, no span context (no enter/exit tracking, so
`Span::current()` stays empty and no line carries a span id). The sink never
fails the operation it logs: a read-only or missing directory leaves the
harness unlogged.

The archive rotation means a reader that only opens `harness.jsonl` loses the
history from the first rotation on: `scripts/bench-stats.py` still reads the
live file alone.

## Public API

`ENV_LOG`, `ENV_LOG_DIR`, `LOG_FILE`, `init_with_agent_dir`, `init_in`,
`log_path`.