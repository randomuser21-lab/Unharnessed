# uh-cli

The `unharnessed` binary and composition root.

## Scope

- Argument parsing, mode selection and exit codes. Modes: `-p` (print; text
  by default, `--mode json` for the event stream), `--mode acp`, and the
  terminal UI when launched in a terminal without either. Commands: `mcp add|list|get|remove`,
  `model list`, `completions`, `man`. Help is a flag, never a verb:
  `unharnessed --help` for the surface, `unharnessed <command> --help` for one
  command, and `unharnessed help` is a prompt like any other word. The daemon modes and their commands
  (`agents`, `attach`, `status`, `doctor`, `shutdown`, `update`, `schedule`,
  ...) were removed, and their names are **not** reserved: `unharnessed
  status` is a prompt and starts a session, exactly like any other word.
- **Print runtime** (`print_runtime.rs`): drives the in-process session engine
  for `-p`. It admits the prompts, runs the turn-boundary compaction checks
  (`print_boundary.rs`: provider retry/failover, overflow compact-and-retry,
  threshold), emits the json event stream (session header,
  `message_update` deltas, tool events, `compaction_start`/`compaction_end`,
  `session_action_update`), and picks the terminal result
  (stdout, stderr, exit code). Once the prompts settle, it runs the session's
  wakes (a background `bash()` completion, a quota reset) as further
  turns, waiting at most `--background-wait-ms` (default 10 minutes) each
  time. The kernel shuts down before the process exits: a persisted
  session flushes its snapshot, so `-c` (and the internal
  `--unharnessed-resume` the terminal UI passes) revives the Python namespace, and
  the background commands still running die with it.
- **Session slash commands** (`print_session_command.rs`): prompts that are
  `/compact` run through the uh-core session-command executor instead of
  reaching the model.
- **ACP** (`--mode acp`): wires uh-daemon's ACP transport to the same headless
  engine builder, and hands it the provider catalog reader.
- **Provider credentials**: API keys for OpenAI-compatible endpoints, read
  from `~/.unharnessed/models.toml`. No browser sign-ins, no provider-specific
  login flows, and no `/login` surface: the key lives in that file.
- **Terminal UI**: a terminal launch without `-p`/`--mode` opens uh-tui's
  live session. It starts this binary again as its agent (`--mode acp`),
  with the launch's own options (`args::agent_args`: the arguments without
  the messages and the `@file`s, which the UI sends itself) from the folder
  the launch was in, and is its ACP client. The UI can leave that
  conversation for another (a new one, a saved one), on an agent started
  for it: it gets the same arguments without what chose the launch's
  (`--continue`, `--fork`; `--no-session` too for a saved one). A saved
  conversation is opened by name through the internal
  `--unharnessed-resume` selector, which the UI passes and the flag surface
  does not advertise; the UI opens its own picker. The UI opens a server's port in the browser with
  the command `BROWSER` names (its words, then the address), else as the
  sign-ins do (`uh_core::platform::browser`).
- **Packaged layout**: the binary plus `package.json`, `unharnessed-runtime/`
  and `skills/`, resolved from the executable's directory (a link to the
  binary is followed to it: `uh_types::platform::executable_dir`); the hidden
  `--unharnessed-bootstrap` flag pre-builds the kernel venv. Verifier:
  `tests/packaged_layout_e2e.rs`. `scripts/unharnessed-package.sh` archives
  this layout; the release attaches the archive and its SHA-256. There is no
  installer: unpack the archive and run the binary from there.

## Non-goals

No business logic: it composes uh-core, uh-daemon, uh-ai and uh-agent through
their public APIs.

## Public API

`init_logging()`, the binary's one call before anything else, and
`main_with_runtime(args)`, the whole argv-to-exit-code path; then the
`print_runtime` module and its `run(&RunOptions)`. Everything else — `args`,
`mode`, `public_command`, `mcp_command`, the surface renderers — is
`pub(crate)`: this crate is a composition root, not a library.

## Depends on

uh-types, uh-ai, uh-agent, uh-core, uh-daemon, uh-tui (one-way, composition root).
Verifiers (binary-level E2E, each driven against the real executable):
`tests/acp_agent_driven_e2e.rs`, `tests/acp_config_option_e2e.rs`,
`tests/acp_mode_e2e.rs`, `tests/cli_surface_e2e.rs`,
`tests/context_fold_e2e.rs`,
`tests/large_tool_result_e2e.rs`, `tests/lock_compat_e2e.rs`,
`tests/packaged_layout_e2e.rs`, `tests/print_runtime_e2e.rs`,
`tests/session_selection_e2e.rs`, `tests/tool_usage_log_rotate_e2e.rs`.

## A note on `TS` references

Comments name the TypeScript product this CLI was ported from
(`main.ts`, `cli/*.ts`) as the origin of a behaviour, never as a source file
in this repository: no `.ts` file exists here. They are the reason a
counterintuitive arm does what it does, and the Rust code is the
specification.
