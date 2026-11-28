# Persistent todo list — implementation & verification trace

Base: `40b5eb1f7` (release profile untouched, `Cargo.toml` not modified).

## 1. The `goal` host-request path (reference for `todo`)

1. The model calls `await goal.create(...)` in the persistent kernel. The bundled
   Python skill `skills/goal/src/goal/__init__.py` type-checks its arguments and
   calls `rlm.host_request("goal.create", payload)`.
2. `unharnessed-runtime/src/rlm/__init__.py::host_request` merges the payload
   with `{"type": request_type}` (the type goes last so a payload cannot reroute
   it), awaits `repl.host_request(...)`, and converts `status: error` into a
   Python `RuntimeError`.
3. The kernel manager (`crates/uh-core/src/kernel/manager/host_requests.rs`)
   validates the payload object/type, attaches the spawning cell's source (capped
   at 2 KiB), and dispatches to the session's registered handler.
4. `SessionRuntime::register_host_handlers`
   (`crates/uh-core/src/session_engine/runtime.rs`) registered `goal.get/create`
   and the settling `goal.complete/block` handlers; they lock the shared
   `GoalDriver` and the `SessionManager` and call
   `session_engine/host_requests.rs::handle_goal_host_request`.
5. `GoalDriver` (`session_engine/goal_driver.rs`) mutates state through
   `set_state`, which appends a `thread_goal_state` custom entry and flushes it
   before updating the in-memory state — so a failed write changes nothing.
6. On resume the driver is rebuilt from `SessionManager::active_goal_state()`
   (latest valid custom row on the active branch, or the windowed snapshot's
   `goal` field), so compaction and a new process do not lose the goal.

`todo` follows the same six steps, with its own `TodoState`, custom row type,
driver, handlers and window hydration. It stays a Python API in the single
native `ipython` tool — no second native tool is added.

## 2. Failure modes (listed before implementation)

| # | Failure | Guard / check |
|---|---------|---------------|
| 1 | `todo.add` given a non-string, empty/whitespace-only, or >500-char text | strict Python type check + host-side trim/char-count validation; no mutation on error |
| 2 | `todo.update` with a non-int id, `0`/negative id, non-string text, unknown status, or text that is empty/too long | Python checks `type(id) is int`; host checks `as_u64()`/`>0` and exact status vocabulary; error leaves state untouched |
| 3 | `todo.complete`/`todo.remove` given an id that does not exist (or was already removed) | explicit "no todo item with id N" error, no mutation |
| 4 | 51st item added | `MAX_TODO_ITEMS = 50` enforced host-side with a clear error; state unchanged |
| 5 | Compaction then resume in a new process loses the list | persist a `thread_todo_state` custom row; retain it in the windowed-session metadata and hydrate it into the window snapshot (snapshot version bump), so the row survives the compaction cut |
| 6 | Skills not installed (or import failed) | bootstrap pre-import wrapper binds `todo` to a stub raising `RuntimeError` and reports the import error via the existing marker; no handler is needed for the stub to fail loudly |
| 7 | Session with no goal | `todo.list()` returns `goal: null`; add/update/remove/complete/clear never require a goal |
| 8 | Id reuse after `clear()` / branch adoption | `next_id` is persisted with the items and never rewound; ids stay unique within a session |
| 9 | Concurrent host requests | the handler locks the shared driver and session mutex for the whole read-modify-write; commits are sequential |
| 10 | Persist I/O failure | commit appends + flushes before adopting the new state in memory (goal-driver pattern), so a retry sees the old state |
| 11 | Unknown request type / malformed persisted row | `todo.*` dispatcher rejects unknown types; `is_persisted_todo_state` makes load ignore corrupt rows and fall back to an empty list |
| 12 | Byte-vs-char limits for Unicode text | limits use `chars().count()` host-side and `len(s)` Python-side (Python counts code points) |

## 3. Verification trace

Commands were run from the worktree root unless noted. One cargo at a time;
only the debug binary is built (no release/dist build was requested or run).

### Pre-change baseline (installed 0.9.8 binary, before the patch)

See the `baseline` phase of the E2E script below: the pre-change binary has
no `todo` skill and `import todo` fails in the kernel.

### Build / lint / prompt guards

```
$ cargo check --locked --workspace          # early structural check
    Finished `dev` profile ... 4m35s
$ cargo clippy --locked --workspace --all-targets -- -D warnings
    Finished `dev` profile ... 2m53s
$ cargo check -p uh-core && cargo check -p uh-cli
    Finished `dev` profile ... 2m10s / 1m05s
$ cargo test -p uh-core --lib -- --nocapture
    test result: ok. 723 passed; 0 failed; 3 ignored (49.40s)
$ cargo test -p uh-core --test prompt_guards
    test result: ok. 5 passed; 0 failed
$ UH_UPDATE_GOLDEN=1 cargo test --locked -p uh-core --test golden_system_prompt
    test system_prompt_matches_golden_snapshot ... ok
    golden corpus: 1 skill_count change + the new core.md rule
$ cargo test -p uh-core --test golden_system_prompt      # regeneration checked
    test result: ok. 1 passed; 0 failed
$ cargo clippy -p uh-core --all-targets -- -D warnings && \
  cargo clippy -p uh-cli --all-targets -- -D warnings
    Finished `dev` profile ... 5m07s / 3m39s
```

The `prompt_guards` inventory test (`TS_PACKAGED_SKILL_SET`) was updated to
include the new intentional bundled skill; its assertions (documentation and
prompt-surface coverage) were not weakened. The golden corpus was regenerated
with the test's own `UH_UPDATE_GOLDEN=1` path, not by editing the test.

### Python runtime tests

```
$ cd unharnessed-runtime && PYTHONPATH=src python3 -m unittest discover -s test
Ran 241 tests ... FAILED (failures=4, errors=3)
```

The remaining failures are pre-existing environment issues unrelated to this
patch: `test_mcp.py` needs the optional `mcp` SDK (not installed), and four
`test_bash.py` journal/permission tests expect a non-root user. After installing
`dill` for the host Python (a test dependency absent from this box), all
non-environment tests pass; no runtime file was modified.

### E2E on the real binary

The debug binary was produced by `cargo test -p uh-cli --test acp_mode_e2e`
(no release/dist build). That suite itself failed at that moment because the
box's 7.6 GiB zram `/tmp` was full (`StorageFull`), not because of this patch;
after the user freed `/tmp`, the targeted checks below were rerun with
`TMPDIR=/home/lancelot/.cache/uh-tmp`.

Baseline (installed 0.9.8 binary, with its own package dir so it cannot see
this worktree's `skills/`):

```
$ UNHARNESSED_BIN=target/debug/unharnessed \
  UNHARNESSED_BASE_BIN=/home/lancelot/.local/bin/unharnessed \
  TMPDIR=/home/lancelot/.cache/uh-tmp \
  python3 scripts/unharnessed-todo-e2e.py e2e-todo-out
PASS  baseline: the pre-change binary has no pre-imported todo skill
      (no `skill:todo` command; `ModuleNotFoundError: No module named 'todo'`)
```

After the patch, same command (final run):

```
PASS  baseline: the pre-change binary has no pre-imported todo skill
PASS  todo.list on a fresh session
PASS  todo.add returns the list with 1-based ids
PASS  todo.update/complete move the item through in_progress to done
PASS  invalid types, ids and statuses are rejected explicitly
PASS  todo.list carries the active goal objective
PASS  the plan survives /compact
PASS  the session file is on disk
PASS  the agent exits cleanly
PASS  the plan survives a --resume in a new process
PASS  the resumed agent exits cleanly
ALL TODO E2E CHECKS PASSED
```

The full command/output traces are in `e2e-todo-out/*.out` (ACPs frames for
`baseline`, `main`, `resume`), which this script regenerates. Two earlier runs
failed for script-only reasons (an unmatched `)` in a test cell, and a split
turn consuming a second faux summary response); both were fixed in the script,
not by weakening a check. The final run is the one reported above.

## 4. Decisions and known limits

- **Storage**: one `thread_todo_state` custom row per mutation, appended and
  flushed before the in-memory state changes (the `GoalDriver::set_state`
  contract). The row stores `items` plus a monotone `next_id`. The windowed
  session walk hydrates the newest row into the snapshot (version bumped
  7 -> 8 so no stale sidecar is served) and keeps a single metadata row from
  the discarded prefix, so compaction and resume both restore the plan.
- **Limits**: 50 items, 500 characters per item, checked host-side by code
  point count and client-side with the same rule. Text is trimmed. Ids are
  positive integers, never reused after `remove`/`clear` within a session.
- **Goal link**: every reply carries `items` and `goal` (`{objective, status}`
  or `null` for an idle/no-goal session). A goal is not required to use the
  list; `goal.*` behaviour is unchanged. The model is told in `core.md` to
  use the list for multi-step work and skip it for trivial work; `todo/SKILL.md`
  documents the API and the limits.
- **Packaging**: `skills/todo/SKILL.md`, `pyproject.toml` and
  `src/todo/__init__.py` are `git add`-ed so `unharnessed-package.sh` includes
  them.
- **Known limits**: no `/todo` slash command was added (the optional item);
  the CLI command vocabulary is unchanged. `todo` state after a `rewind` is
  reloaded from the selected branch, but the kernel's Python namespace still
  holds whatever the model cached there, exactly as for other session state.
  The host response includes a completed goal's objective with status
  `complete` (a terminal goal is not hidden from the list). The Python
  runtime unit suite in this box still has pre-existing environment failures
  (missing optional `mcp` SDK, root-vs-permission bash tests); no runtime
  file was changed.
- **Build rule note**: an early debug `cargo build -p uh-cli` was run before
  the corrected build rules arrived; no `--release`/`--profile dist` build or
  test was ever run. Iteration afterwards used `cargo check`, targeted
  `cargo test -p ...` and targeted `cargo clippy -p ...`.
