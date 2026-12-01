# Container benchmark harness

A reproducible benchmark for a coding agent. Each task runs in a fresh
container that holds the agent binary, the task, and a private agent
configuration, so a run measures the agent and not the host.

## Layout

```
bench3/
  Dockerfile   image: interpreter, kernel venv, agent configuration
  run.py       runner: one container per task, sampling, records
  .gitignore   config/ and runtime/ are generated, not committed
```

`config/` and `runtime/` are staged before the image is built:

* `config/` is a copy of the agent state directory (providers, model
  catalog, settings). The image sets `UNHARNESSED_CODING_AGENT_DIR` to it,
  which is what makes model resolution work inside the container.
* `runtime/` is the kernel runtime package; the image installs it into a
  dedicated virtualenv at `/opt/kernel` together with the default REPL
  packages, and points `UNHARNESSED_KERNEL_PYTHON` at that interpreter.

## Task layout

A task directory is mounted read-only at `/task` and copied to `/work` at
container start, so a run never mutates the checked-in fixtures:

```
<task>/
  TASK.md      the instruction handed to the agent
  fixtures/    inputs the task needs
  tests/       the pytest that decides pass or fail
```

The deciding test must fail before the agent runs. A task whose test passes
on the untouched fixtures has no oracle.

## Run

```
python3 bench3/run.py --tasks <task-root> --out <output-dir> \
    [--jobs N] [--timeout SECONDS] [--id task-a,task-b]
```

The runner builds the image, then for each task:

1. clears the output directory (through a container, since the agent writes
   as root),
2. starts a detached container with the task read-only, the binary
   read-only, the configuration, and `/out` for artifacts,
3. samples `docker stats` once a second while the container is alive,
4. runs the agent on `TASK.md`, then the task's pytest,
5. records one JSON object and removes the container.

## Recorded per session

| Field | Source |
|---|---|
| `passed`, `exit_code` | task pytest |
| `requests`, `retries` | `request_end`, `request_retry` events |
| `input_tokens`, `output_tokens` | `request_end` usage |
| `request_ms_p50` | `request_end` durations |
| `tool_calls`, `tool_failures`, `tool_success_rate` | `tool_start` / `tool_end` (`ok`) |
| `tools` | per-tool call counts |
| `actions` | every JSONL event of the session |
| `peak_memory_bytes` | maximum sampled `MemUsage` |
| `cpu_p50_pct` | median sampled `CPUPerc` |
| `samples` | number of samples taken |

The session log is the agent's own JSONL, written under the output
directory, so tokens, retries and tool outcomes are attributed to one
session and one container.

## Aggregate

`run.py` writes `<output-dir>/records.json`, sorted by task id, and prints
`passed/total`. Resource fields are per task, so a report can group by
capability (context pressure, error recovery, plan persistence,
verification) instead of by model.

## Notes

* The container needs the agent's provider reachable, so it runs with the
  default bridge network; filesystem and process isolation still hold.
* Sampling is one call per second: peaks shorter than a second are not
  captured, and `peak_memory_bytes` is the sampled maximum, not the cgroup
  `memory.peak`.
* A task that passes on the first attempt and a task that passes after
  twenty requests are both `passed`; the request, retry and token fields
  are what separate them.