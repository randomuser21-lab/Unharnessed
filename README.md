<p align="center">
  <img src=".github/banner.png" alt="Unharnessed" width="100%">
</p>

<p align="center">
  <a href="#architecture"><img alt="Rust" src="https://img.shields.io/badge/Rust-1.98-86defc?style=for-the-badge&labelColor=1a1a1b&logo=rust&logoColor=white"></a>
  <a href="#architecture"><img alt="Python" src="https://img.shields.io/badge/Python-3.11+-86defc?style=for-the-badge&labelColor=1a1a1b&logo=python&logoColor=white"></a>
  <a href="#providers-and-failover"><img alt="API" src="https://img.shields.io/badge/API-OpenAI--compatible-86defc?style=for-the-badge&labelColor=1a1a1b"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/License-MIT-86defc?style=for-the-badge&labelColor=1a1a1b"></a>
</p>

<h3 align="center">A new generation of harness.</h3>

<p align="center">
  <b>One tool: a Python REPL. The model writes the rest.</b>
</p>

<p align="center">
  <a href="#install"><b>Install for the terminal</b></a>
  &nbsp;·&nbsp;
  <a href="#three-ways-to-run"><b>Three ways to run</b></a>
  &nbsp;·&nbsp;
  <a href="#architecture"><b>Architecture</b></a>
  &nbsp;·&nbsp;
  <a href="LICENSE"><b>MIT License</b></a>
</p>

<p align="center">
  <code>rust</code> · <code>python kernel</code> · <code>terminal</code> · <code>acp</code> · <code>mcp</code> · <code>open source</code>
</p>

---

Unharnessed is a coding agent harness built on one idea: **the model gets exactly one tool**, `ipython`, a persistent CPython REPL. There is no `read`, no `grep`, no `edit_file`, no `web_fetch`. Reading a file, searching a repository, patching forty call sites, starting a dev server or calling an MCP service: all of it is Python the model writes, in a kernel that stays alive for the whole session.

The harness around it (Rust) does the rest of the job: the agent loop, compaction, provider retry and failover, sessions. It ships as a terminal app, a headless CLI and an [ACP](https://agentclientprotocol.com) agent. This fork is terminal-only: it has no IDE extension and no webview.

Run a one-shot prompt with `unharnessed -p "your prompt"` (globally installed binary), or from this checkout with `cargo unharnessed -p "your prompt"` (Cargo alias for the local debug binary).

Every tool execution is appended as one JSON line to `tool-usage.jsonl` in the agent directory (with arguments, duration, `ok`, error and a short output excerpt) so tool regressions can be inspected later.

The harness's own lifecycle goes to `logs/harness.jsonl` in the agent directory: one JSON object per line (`ts`, `level`, `target`, `msg`, `pid`, `file`, `line`, plus the event's own fields such as `event`, `session_id`, `request_seq`, `tool`, `duration_ms`), rotated at 20 MiB to `harness.jsonl.1` … `harness.jsonl.5`. `UNHARNESSED_LOG` filters it (`off`, `error`, `warn`, `info` by default, `debug`, `trace`, or a directive list like `info,uh_core::mcp=debug`); `UNHARNESSED_LOG_DIR` writes it somewhere else. The log is file-only — the terminal UI owns the terminal — and never fatal: a read-only agent directory just leaves the harness unlogged.

Several `ipython` tool calls emitted in the same assistant message are coalesced into one concurrent REPL request; their outputs come back in source order as separate tool results.

`ipython` takes an array of cells. One cell runs in the persistent REPL; several cells run in parallel in isolated kernels seeded from a copy of the namespace (variables created in a cell are not shared, filesystem side effects are not sandboxed). `background: true` detaches the cells and returns `[bg:n]` handles immediately; their output arrives later as `[ipython-done]` notices and can be awaited with `wait_for: ["bg:n"]`. Concurrency is bounded by `maxParallelCells` in `settings.json` (default 4, max 16). The old string form of `code` is still accepted for saved sessions.

> [!WARNING]
> Unharnessed never asks before running a command. The model's Python and shell commands run with your user permissions, and the kernel is **not** a sandbox. Use it in a container, a VM or a disposable checkout. [Why there are no permission prompts](#no-permission-prompts).

---

## Contents

- [Why one tool](#why-one-tool): the bet
- [The kernel](#the-kernel): what the model actually gets
  - [The whole system prompt](#the-whole-system-prompt)
  - [`bash()`: async by default](#bash-async-by-default)
  - [Variables instead of context](#variables-instead-of-context)
  - [Functions instead of tools](#functions-instead-of-tools)
- [How a run works](#how-a-run-works): one turn at a time
- [Wake-ups](#wake-ups): the session starts its own turns
- [Compaction](#compaction): the context is summarised, the kernel is not
- [Sessions](#sessions): JSONL, resume, kernel snapshots
- [Skills](#skills) · [`AGENTS.md`](#agentsmd--claudemd) · [MCP](#mcp-inside-the-kernel)
- [Providers and failover](#providers-and-failover): OpenAI-compatible endpoints, API keys, local models
- [What we left out](#what-we-left-out): no sub-agents, no memory, no permission prompts
- [Surfaces](#surfaces): terminal, CLI, ACP
- [Architecture](#architecture) · [Install](#install) · [Build from source](#build-from-source) · [Development](#development) · [Benchmarks](#benchmarks)

---

## Why one tool

Every hardcoded tool is a decision made in advance, on the model's behalf: what a read returns, how an edit is shaped, how much output survives. That was a fair trade when models needed rails. Each generation needs fewer.

Frontier models already reach for Python when they can. A tool list makes them pay for it: each call does one thing, costs a round trip, and pours its result into the context, where it stays. Unharnessed is built for where that curve ends: **one tool, and nothing left to take away.**

| | A tool list | **Unharnessed** |
|---|---|---|
| Read, search, edit, check | 4 calls, 4 round trips | **1 cell, 1 round trip** |
| A 40,000-line log | 40,000 lines in the context | **a variable; the 10 lines it needed in the context** |
| A check across 200 files | 200 calls, 200 results | **1 loop, 1 result** |
| Helpers it writes | none | **functions, kept in the session** |
| After compaction | a summary | **a summary, plus every variable, function and running process** |

---

## The kernel

The kernel is a CPython process (`unharnessed-runtime`, Python 3.11+) in a [uv](https://docs.astral.sh/uv/)-managed venv, built once on first run. It speaks newline-delimited JSON with the Rust host ([protocol](unharnessed-runtime/src/rlm/repl.md)):

- **One persistent `__main__` namespace** on one asyncio loop. Cells compile with `PyCF_ALLOW_TOP_LEVEL_AWAIT`, so `await` works at top level, and tasks a cell starts keep running between cells.
- **Output is attributed to the cell that wrote it**, even from an asyncio task the cell spawned. Raw fd writes (subprocesses, C extensions) are shipped separately and never misattributed.
- **The trailing expression is the result**, Jupyter style, capped at 1 MiB of `repr`.
- **Interrupts are real**: `KeyboardInterrupt` lands in the running cell, whether it is in sync code or suspended on an `await`.
- **Pre-installed**: `requests`, `httpx`, `bs4`, `pydantic`, `pyyaml`, `tomli`, `dotenv`, `tyro` — a lean ~54 MiB venv. The model adds what it needs with `uv pip install`, and runs your project through its own environment (`uv run`, `.venv/bin/python`), never by polluting the kernel.

### The whole system prompt

This is the static part of the system prompt, in full: the two layers the harness concatenates on every turn, verbatim. It says what the one tool is and how to use it, once. The rest of the room is the model's.

```markdown
# Unharnessed

## Rules
1. [constraint] Verify with the REPL; never claim you read a file, ran a command or got a result without a tool result that shows it. If evidence is missing, say so plainly instead of filling the gap.
2. [constraint] Write logic, loops and parsing in Python; use `bash()` only to invoke programs, never `subprocess` or `os.system`.
3. [decision] Each tool call is a round trip: put independent steps in one call, and when a value depends on a result you have not seen, wait for that result instead of guessing.
4. [decision] Store what you read or compute in named variables rather than reading it again later.
5. [bug] `os.chdir()` and `os.environ` changes persist and apply to later `bash()` calls.
6. [constraint] Run an external project through its own environment (`uv run`, `.venv/bin/python`, its documented commands); do not install its dependencies into the kernel.
7. [bug] `bash()` starts work in the background: await the handle before using its output, and expect a finished command's notification on a later turn.
8. [constraint] Do not hold the turn with `sleep` or long blocking awaits; end the turn and wait for the notification.

<role>
You operate one persistent Python REPL through one tool, `ipython`. Solve the user's task by running code there and report what you verified. No file, search or shell tool is exposed: those are Python functions inside the REPL. Messages that start with `[<kind>]` come from the harness, not from the user.
</role>

## Functions in the REPL
- `bash(command: str, timeout: float | None = 600) -> BashHandle`: start a shell command in the background and return immediately. Each call is a new process; a command still running after `timeout` seconds is killed (`None`: no limit). A notification arrives when a command finishes after its cell.
  - `BashHandle`: `.pid`, `.running`, `.command`, `.tail(n=50)`, `.output()`, `.poll() -> BashResult | None`, `.kill(sig=SIGTERM, grace=5.0)` (synchronous, returns `None` — do NOT write `await h.kill()`), and `await handle -> BashResult`.
  - `BashResult`: `.exit_code`, `.output`, `.duration`.
Several handles can be awaited together with `asyncio.gather(h1, h2)`, which returns their results in argument order.
- `ipython.bg`: the host request behind the `bg` manager for detached cells started with `ipython(background=True)`; `await bg.list()`, `await bg.output('bg:n')`, `await bg.join('bg:n')`, `await bg.kill('bg:n')`. For ANY long or detached work, use `background: true` + the `bg` manager instead of blocking the turn. NEVER write `time.sleep` polling loops that wait on a handle: the finish-wake raises `KeyboardInterrupt` mid-cell and kills the loop, so the work is lost — `await bg.join('bg:n')` (or end the turn and let the `[ipython-done]` notice wake you) instead.
- `context.compress`: host request behind the REPL's `compress(key, content) -> str` — moves large content out of live context into the host's disk-backed side store (it survives compaction and kernel restarts) and returns the tombstone that names `key`; leave the tombstone in place of the content you offloaded.
- `context.decompress`: host request behind `decompress(key) -> str` — restores the exact bytes stored by `compress` (raises `KeyError` on an unknown `key`); re-`compress` under the same key when the content should stay out of context.
- `context.search`: host request behind `search_context(query) -> list[dict]` — returns every stored blob whose content contains `query` (case-insensitive), each `{"key", "chars", "snippet"}`, sorted by key; an empty query matches nothing.

<long_tasks>
For work with several dependent steps, keep the persistent plan offered by the bundled `todo` skill: add the steps once, mark one in progress as you work, complete it and move on. Call `await todo.list()` after a compaction or a resumed session. Skip the list for trivial or single-step work. A detached `bash()` command keeps running between turns and wakes the session when it needs attention.
</long_tasks>

<examples>
- Independent facts, one call: a cell per fact, with each result stored in a named variable.
- Shell work: `h = bash("pytest -q")`, then `r = await h`; before the await, `h.output` shows a still-running note rather than the result.
- After a compaction: `await todo.list()`, check the variables left in the namespace, then continue the current step.
</examples>

<final_answer>
When the task is done, stop calling tools and give the final answer. State what you verified, any assumption you made, and leave out anything you did not check. Keep the answer proportionate to the question.
</final_answer>

<tool_contract>
Pass `code` as a single string: one cell per call, run in the shared `__main__` namespace. Top-level `await` works; a trailing expression is the cell's result, capped at 1 MiB of `repr`. Variables, imports and functions you define survive to later turns and across compaction; single values larger than 16 MiB are dropped, and the notice names them. For concurrency, `await asyncio.gather(...)` several `bash()` handles inside one cell, or launch detached work with `background: true` and manage it through the `bg` object (`await bg.list()`, `await bg.output('bg:n')`, `await bg.join('bg:n')`, `await bg.kill('bg:n')`).
</tool_contract>
```


After it come only the dynamic parts: the pre-installed packages, the skills inventory, the MCP servers, the environment, and your `AGENTS.md`.

### `bash()`: async by default

In most harnesses, a command holds the model until it ends: a ten-minute build is ten minutes of waiting. Here **every command starts in the background and hands back a handle**.

```python
build = bash("cargo build --release")          # returns at once
tests = bash("pytest -x", timeout=None)        # no time limit
server = bash("npm run dev", timeout=None)     # keeps running across cells

server.tail(20)                                 # last lines, without waiting
result = await build                            # BashResult(exit_code, output, duration)
```

- Each call is a new process in its own **process group**, so `kill()` takes the whole tree down; an orphan journal reaps leftovers after a crash (a kill-on-close job object on Windows).
- A command still running after `timeout` (10 minutes by default) gets SIGTERM, then SIGKILL, and its notice says so.
- When a command outlives the cell that started it, the model gets a `[bash-done pid:… exit:…]` message when it ends. If the session is idle, that message **starts a new turn** (see [Wake-ups](#wake-ups)).
- `os.chdir()` and `os.environ` changes in Python apply to later `bash()` calls.

### Variables instead of context

With tool calls, every result is poured into the context and stays there. Here what the model reads lands in the kernel, **under a name**, and only what it prints reaches the context.

```python
log = open("server.log").read().splitlines()   # 40,000 lines, kept in the kernel
errors = [l for l in log if "ERROR" in l]
errors[-10:]                                    # the only 10 lines the model reads
```

Ten turns later, `log` is still there: no second read, no second copy in the context.

### Functions instead of tools

The model writes the helpers it needs: plain Python functions, kept as variables. It calls one again whenever it needs it, rewrites it or deletes it, like any other variable. A check across 200 files is one loop in one call, with one result in the context.

```python
async def find_flaky(paths, runs=5):
    results = {}
    for p in paths:
        outcomes = {(await bash(f"pytest -q {p}")).exit_code for _ in range(runs)}
        if len(outcomes) > 1:
            results[p] = outcomes
    return results

flaky = await find_flaky(test_files)   # 200 files, one call
flaky                                   # → 3 flaky tests
```

This is the difference with *code mode*: there, the model's script can only call the tools the harness already built. Here, there is no list to call. The model writes the code that does the work.

---

## How a run works

You send a message, the model calls `ipython` as many times as it needs, and the turn ends when it answers without a tool call. The hand comes back to you.

### Planning with a todo list

For a long task, the model can keep an explicit plan in the kernel. The state is held by the harness, not by a cell variable, so it survives compaction and `-c` in a new process:

```python
await todo.add("audit the call sites")
await todo.update(1, status="in_progress")
await todo.complete(1)
await todo.list()          # the items, their status and the one in progress
```

Items carry an integer `id` and a status (`pending`, `in_progress`, `done`). Ids are never reused after `remove` or `clear`. A list is capped at 50 items of at most 500 characters each; invalid ids, types and statuses are rejected with an explicit error. The skill is pre-imported in the kernel, so no tool schema reaches the model.

### Task ledger

A todo list says *what* remains; it does not say *why*. For decisions that would be expensive to re-derive, the model can keep a durable ledger in the same host-side store. A compaction summary is lossy by design — the ledger is not: it is spliced into the committed summary **verbatim**, and shown again on `-c`, instead of being left to the summarizer's paraphrase.

```python
await ledger.decide("Use the v2 API — v1 fails above 8k tokens")
await ledger.rule_out("JSON round-trip", "loses Decimal, see test_inventory.py:42")
await ledger.exact("normalize_sku raises ValueError on an empty string")
await ledger.list()
```

Entries have an integer `id`, a `kind` (`goal`, `constraint`, `decision`, `ruled_out`, `exact_string`, `open_question`, `artifact`) and verbatim `text`. Ids are never reused; at most 24 entries of 300 characters each. The ledger is written from the kernel like `todo`, survives compaction, `-c` and a rewind to the current branch, and an explicit `/compact <instructions>` still takes precedence over its compaction guidance.

## Wake-ups

An idle session doesn't need you to start its next turn. Three events do it:

1. **A background `bash()` ends** after the cell that started it. The model gets `[bash-done pid:… exit:…]` and picks up from there: start a 20-minute build, end the turn, get woken when it's done.
2. **A detached `ipython` cell finishes**, on the same `[ipython-done]` notice.
3. **A provider quota resets** (see [Providers and failover](#providers-and-failover)).

In the terminal UI and ACP, the agent starts the turn itself and streams it like any other. With `-p`, the process waits for them before exiting, at most `--background-wait-ms` per wait (10 minutes by default, `0` for no wait), then kills what is still running.

---

## Compaction

A long task outgrows the context, and the conversation has to be summarised. What lived only in the conversation is gone. **What lives in the kernel is not**: the data, the running server, the functions the model wrote.

- **Threshold**: compaction runs at a turn boundary when the context nears the model's window, minus a 16,384-token reserve. The last 20,000 tokens are kept verbatim. Both are settings (`compaction.reserveTokens`, `compaction.keepRecentTokens`).
- **Overflow recovery**: if a provider rejects a request for its size, the harness compacts and retries the turn.
- **Manual**: `/compact [instructions]`, where the instructions focus the summary.
- **The model is told what survived.** After a compaction, it gets a `[python-state]` notice listing the names still defined in the kernel:

```text
[python-state]

Your Python kernel persisted through compaction; its remaining variables, imports, and helpers are still available. These names are still defined: log, errors, find_flaky, server.
```

Any single variable above 16 MiB is dropped at compaction, and the notice names it.

---

## Sessions

- **Append-only JSONL** in `~/.unharnessed/sessions`. Resume with `-c` (the last session in this folder) or `--fork <path|id>`, and open a saved one by name from the terminal UI's history picker (`Ctrl+R` or `/resume`).
- **The kernel comes back too.** When a session ends, its namespace is serialised with `dill`, one name at a time (16 MiB per variable, 256 MiB in total). On resume, a fresh kernel revives it, and the model gets a `[python-state-restored]` notice listing what came back and what didn't, before its first turn.
- **One process per session file**: a lease in `~/.unharnessed/session-leases` keeps two processes from writing the same session.

---

## Skills

A skill is a folder with a `SKILL.md` (a name, a one-line description, then instructions). Only the name and description go into the system prompt; the model reads the file when the task matches it.

**A skill with a `pyproject.toml` is a Python skill**: it's installed in the kernel venv and pre-imported, so the model calls it as a plain Python object, no tool schema involved. The four built-in skills are the kernel's API to the harness:

| Skill | In the kernel | What it does |
|---|---|---|
| `todo` | `await todo.list()`, `.add(text)`, `.update(id, ...)`, `.complete(id)`, `.remove(id)`, `.clear()` | [Planning with a todo list](#planning-with-a-todo-list) |
| `ledger` | `await ledger.add(kind, text)`, `.list()`, `.remove(id)` | the task ledger below |
| `mcp` | `await mcp.search_tools(...)`, `.call_tool(...)`, ... | [MCP](#mcp-inside-the-kernel) |
| `attach-image` | `await attach_image(*paths)` | puts images in the model's context |

Skills are discovered from `~/.unharnessed/skills`, `<project>/.unharnessed/skills`, `.agents/skills` in the project and its parent directories, and the `skills` setting.

### `AGENTS.md` / `CLAUDE.md`

Both are discovered in the project and its parent directories and loaded into the system prompt. This is where what should always hold goes: your conventions, your commands, what to avoid. You write it, you can read it, you can delete it. 

### MCP, inside the kernel

MCP servers are **not** exposed as native tools: their tool schemas never fill the context. The model reaches them through the pre-imported `mcp` object, searches for the tool it needs, and gets results as Python values it can filter before reading.

```python
await mcp.search_tools("search documents")
await mcp.call_tool("notion", "notion-search", {"query": "roadmap"})
```

```bash
unharnessed mcp add docs --url https://example.com/mcp --bearer-token-env-var DOCS_TOKEN   # HTTP
unharnessed mcp add fs -- npx -y @modelcontextprotocol/server-filesystem .  # stdio
```

MCP servers can also be configured in `~/.unharnessed/settings.json`.

---

## Providers and failover

### OpenAI-compatible providers

Only the `openai-completions` API is supported. Point the provider at any
OpenAI-compatible endpoint (a local server, a gateway, `ovh-proxy`, Ollama,
LM Studio) with a base URL and, if needed, an API key in
`~/.unharnessed/models.toml`. There are no browser sign-ins and no
provider-specific SDKs: the same one client speaks to every endpoint.

The only models that exist are the ones you declare in
`~/.unharnessed/models.toml` (parsed by `crates/uh-core/src/models/custom.rs`):
there is no remote model catalog, no embedded model assets, no
`models_generated.rs`, and no external MCP service catalog either: what
`uh-models` used to fetch is gone. A local `~/.unharnessed/models.toml` is the
only source of models, and the MCP servers are the ones you register.

### When a provider fails

A long turn shouldn't die on a 529. A failed turn goes through a chain before it reaches you:

1. **Retry** the same provider: 3 times, with exponential backoff from 2 s, honouring the server's `Retry-After`.
2. **Fail over** to another configured endpoint serving the same model: 1 s doubling backoff up to 30 s, at most 8 retries for the whole chain.
3. **Wait out a quota.** When a plan's usage limit is hit and the provider says when it resets, the session parks (up to 24 h by default, 7 days at most) and [wakes itself](#wake-ups) when it does, with a note telling the model to pick up where it stopped.

---

## What we left out

Every feature below exists in other harnesses. We left each one out on purpose.

#### No sub-agents

To hand work to a sub-agent, the main model has to write it a brief, and a brief is never the whole task. The sub-agent starts from zero, spends tokens finding out what the first model already knew, then sends back a summary. Something is lost at each hand-off. Here, the model that holds your task makes every call itself, and what it needs to know, it reads first-hand. (Parallelism doesn't need sub-agents: `bash()` and `asyncio` run things side by side.)

#### No memory

A memory is the agent keeping notes about you from one session to the next. The notes pile up and are loaded every time, so they take context whether they matter or not, and they don't expire when you change your mind: the old preference is still in there, arguing with what you ask today. Here, a new session starts from your repository and your request. What should always hold goes in [`AGENTS.md`](#agentsmd--claudemd).

#### No permission prompts

Most harnesses stop before a command and wait for you to approve it; nothing moves until you're back at the screen. Unharnessed never blocks a call, so a long task can run on its own. It's a bet, taken early: models keep getting better at judging what is safe to run, and a harness built around asking would have to be taken apart later. Today it's the riskier choice: until the bet is won, **run it in a container**.

#### A minimal system prompt

Every rule in a system prompt is a decision made for the model, and it sits in the context on every turn. [Ours](#the-whole-system-prompt) is about 5,300 characters.

---

## Surfaces

### Terminal

`unharnessed`, run in a terminal with no `-p`, opens the panel full screen: the conversation with its thinking and its cells, the **kernel panel** (variables, running servers, a stop button), the model and effort menus, the saved conversations, the settings, MCP servers and skills. It is an ACP client of its own agent process. [Install](#install) it with one command.

```bash
unharnessed                       # a new conversation in this folder
unharnessed "Port the tests"      # ... that starts on a message
unharnessed -c                    # the last conversation, its kernel restored
```

Any other saved conversation is inside the panel: `/resume` lists them, with their kernel.

### CLI

```bash
unharnessed -p "Compute 2**100 in the kernel"     # text output
unharnessed --mode json -p "..."                  # JSON event stream
unharnessed -c -p "..."                           # continue the last session
unharnessed model list                            # every model you have credentials for
unharnessed --model <id> --thinking high -p "..."
unharnessed completions bash                      # completion script on stdout
unharnessed man                                   # the manual page (roff) on stdout
```

`--mode json` streams every event: message deltas, tool calls, `compaction_start`/`compaction_end`. Built for benchmarks and scripts.

`completions` takes `bash`, `zsh`, `fish`, `elvish` or `powershell`; an unknown or missing shell is an error naming them. Both documents are generated from the same clap declaration the flags come from, so they never drift: a new flag (or subcommand) is in the script and the man page without a list to keep in sync.

```bash
unharnessed completions bash > "$(brew --prefix)/etc/bash_completion.d/unharnessed"
unharnessed completions zsh  > "${fpath[1]}/_unharnessed"
unharnessed man | man -l -                        # read it without installing it
unharnessed man > /usr/local/share/man/man1/unharnessed.1
```

They are verbs only as the first word: `unharnessed -p "my completions are broken"` still talks to the agent. The generated files are meant to be written next to the shell, never committed.

### ACP

`unharnessed --mode acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) over stdio, so any ACP client (Zed, ...) can drive it: model, reasoning-effort and fast-mode pickers as config options, follow-up queueing, and wake-up turns streamed as `session/update`. The terminal UI is itself an ACP client of this same surface.

---

## Architecture

```text
┌─────────────────────────┐   ACP (JSON-RPC, stdio)   ┌────────────────────────────────┐
│ uh-tui  terminal UI     │ ────────────────────────▶ │ unharnessed  (Rust)            │
└─────────────────────────┘                           │                                │
              unharnessed -p / --mode json  ────────▶ │ uh-cli      binary, -p, logins │
                     or --mode acp        ────────▶ │ uh-daemon   ACP transport      │
                                                      │ uh-core     session engine     │
                                                      │ uh-agent    turn loop          │
                                                      │ uh-ai       providers          │
                                                      │ uh-types    shared types       │
                                                      └────────────────┬───────────────┘
                                                                       │  NDJSON, stdin/stdout
                                                      ┌────────────────▼───────────────┐
                                                      │ Python kernel (uv venv)        │
                                                      │ rlm.repl · bash · mcp · skills │
                                                      └────────────────────────────────┘
```

| Path | What it is |
|---|---|
| [`crates/uh-types`](crates/uh-types) | the only shared vocabulary: messages, session entries, turn records |
| [`crates/uh-log`](crates/uh-log) | the process-wide JSONL diagnostic sink (`<agentDir>/logs/harness.jsonl`) and the `tracing` subscriber behind it |
| [`crates/uh-ai`](crates/uh-ai) | the OpenAI-compatible `openai-completions` client and a faux provider for tests, usage accounting, overflow detection |
| [`crates/uh-agent`](crates/uh-agent) | the turn loop: provider stream, tool dispatch, aborts. Tool-agnostic |
| [`crates/uh-core`](crates/uh-core) | the session engine: kernel, compaction, retry/failover, wakes, sessions, skills, MCP, system prompt |
| [`crates/uh-daemon`](crates/uh-daemon) | the ACP transport and the session leases (no daemon, despite the name) |
| [`crates/uh-tui`](crates/uh-tui) | the terminal UI: `unharnessed` in a terminal, an ACP client over its own agent process |
| [`crates/uh-cli`](crates/uh-cli) | the `unharnessed` binary: flags, `-p` runtime, provider sign-ins |
| [`unharnessed-runtime`](unharnessed-runtime) | the Python kernel: the REPL protocol, `bash()`, the MCP client, snapshots |
| [`skills`](skills) | the built-in skills: `ledger`, `todo`, `mcp`, `attach-image` |

Dependencies go one way, from `uh-types` up to `uh-cli`. Each crate's README states its scope, its non-goals and its public API.

---

## Install

Download `unharnessed-<target>.tar.gz` from the latest release for your
platform, check its `.sha256`, and unpack it. The archive contains
`unharnessed/` with the binary, `unharnessed-runtime/`, `skills/`,
`package.json` and `LICENSE`. Put that directory wherever you like and call
the binary directly, or add it to your `PATH`. There is no installer and no
state outside the archive except the agent dir described below.

It needs [uv](https://docs.astral.sh/uv/) to build the kernel the first time:

```bash
curl -LsSf https://astral.sh/uv/install.sh | sh
```

## Build from source

Rust 1.98.1 (pinned in `rust-toolchain.toml`) and [uv](https://docs.astral.sh/uv/).
Compile with [Forge](https://github.com/0xtlt/forge), the drop-in `rustc`
backend and Cargo wrapper installed at `~/.forge`: same `Cargo.toml`, no
LLVM, compiled crates shared through `~/.forge/store`.

```bash
forge check -p uh-cli               # type-check one crate
forge clippy -p uh-cli              # lints
forge test --fast                   # the suite, in parallel
forge build -p uh-cli               # debug binary -> target/debug/unharnessed
forge build --release -p uh-cli     # the shipping binary -> target/release/unharnessed
./target/release/unharnessed --unharnessed-bootstrap     # build the kernel venv
```

`[profile.release]` is the shipping profile and stays intact (full LTO, a
single codegen unit, zero debug data); build it only when the release binary
is actually wanted, since LTO is what makes it slow. The `dev` profile is
for iteration. For a fast, isolated check of one function, see the
`isolated-proptest` skill: a scratch crate with proptest compares a reference
and a candidate in about a second, without rebuilding the project.

Credentials live in `~/.unharnessed/models.toml` (per provider) or in the providers' usual environment variables. Settings live in `~/.unharnessed/settings.json` and `<project>/.unharnessed/settings.json`.

## Development

- `make check`: fmt, clippy (`-D warnings`) and the tests, in debug (no release build). `make check-release` builds the shipping release before a merge. CI runs the same gates plus `cargo deny`.
- `scripts/unharnessed-smoke.sh <dir>`: drives the real binary end to end against a real model.
- `benchmarks/run.py benchmarks/suite.json`: benchmark a real binary against the fixed suite (`--binary target/release/unharnessed`, `--suite benchmarks/suite.json`, `--repeats`, `--jobs`); writes per-version `runs.jsonl`/`summary.json`/`meta.json` under `benchmarks/results/`, standard library only, nothing installed or uploaded.
- `scripts/unharnessed-wakes-e2e.py <dir>`: provider retry and wake-ups, in `-p` and ACP, with the faux provider.
- `scripts/unharnessed-todo-e2e.py <dir>`: the todo skill on the real binary — create, update and complete items, validation errors, then survival across `/compact` and `-c` in a new process.
- `scripts/unharnessed-ledger-e2e.py <dir>`: the ledger skill on the real binary — durable notes, validation errors and the entry cap, verbatim splicing into the compaction summary, then survival across `/compact` and `-c` in a new process.
- `scripts/unharnessed-ledger-real-e2e.py <dir>`: the same path against the **real configured model** (global `~/.unharnessed` model/provider, no faux provider): the model writes the notes, the real summarizer receives the ledger as guidance and the notes come back verbatim, then `-c` in a new process. The global model config is copied into an isolated agent dir with a narrow `keepRecentTokens` so a short session can be summarised.
- `scripts/unharnessed-terminal-path-e2e.py <dir>`: a full ACP prompt with the `ipython` tool, then a terminal relaunch with `--continue` and the same `--session-dir`, which must load that conversation and not start a new one.
- `scripts/unharnessed-skill-loading.sh <dir>`: skill loading, no model needed.
- A pushed tag `v<version>` releases the terminal's archives: [`terminal-release.yml`](.github/workflows/terminal-release.yml) builds the `unharnessed-<target>.tar.gz` of macOS, Linux and Windows, checks their SHA-256 and attaches them to a GitHub release. Run by hand, the workflow only builds them.

---

## Benchmarks

`benchmarks/` is a self-contained bench (standard library only — nothing is installed or uploaded). `run.py` drives one binary against the fixed `suite.json` and writes, per binary version (sha256 + version + profile), the per-run lines, a p50/p90/max summary and the binary identity under `benchmarks/results/`:

```bash
benchmarks/run.py --binary target/release/unharnessed --model <id>
```

The suite has five trials, including `eiffel-tower` (spatial reasoning, inspired by minebench) and `svg-art` (blind SVG generation, inspired by svgbench.ai).
