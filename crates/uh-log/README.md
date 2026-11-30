# uh-log

The process-wide diagnostic log: one JSONL sink every crate writes to through
`tracing`.

## Scope

- `init_with_agent_dir` / `init_in`: install the subscriber once per process
  (the `unharnessed` binary calls it before reading its arguments).
- `<agentDir>/logs/harness.jsonl`: one JSON object per event, rotated to
  `harness.jsonl.old` at 20 MiB. Reserved keys: `ts`, `level`, `target`,
  `msg` (only when the event has a message), `pid`, `file`, `line`; the
  event's own fields follow.
- `UNHARNESSED_LOG`: `off`, `error`, `warn`, `info` (default), `debug`,
  `trace`, or a directive list (`info,uh_core::mcp=debug`, longest target
  prefix wins). `UNHARNESSED_LOG_DIR`: the log directory instead of
  `<agentDir>/logs`.
- `log_path`: the file the process writes to, `None` when logging is off.

## Non-goals

No stderr or terminal output (the terminal UI owns the terminal), no log
rotation beyond the single `.old` file, no per-token or per-frame events, no
network or remote sink. The sink never fails the operation it logs: a
read-only or missing directory leaves the harness unlogged.

## Public API

`ENV_LOG`, `ENV_LOG_DIR`, `LOG_FILE`, `init_with_agent_dir`, `init_in`,
`log_path`.