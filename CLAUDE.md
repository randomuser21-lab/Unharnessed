- Never write unit tests just to cover code you just wrote.
- Verify with E2E tests on the real binary, and keep a replayable trace (command + output).
- Never modify an existing test to make it pass: fix the code.
- If you must test an isolated piece, first list how it can fail, then code.
- No E2E for a purely visual change (CSS, text): the user verifies with F5.
- A unit test is still welcome for pure logic with many cases (parser, formatting), as long as its cases come from this failure list and not from the code.

## Specifics of this fork (terminal-only)

- Cargo profiles: `[profile.release]` is the shipping binary's profile — full LTO, a single codegen unit, **zero debug data** — and must not be modified. `[profile.dev]` is for fast iteration. Run `cargo build --release` or `--profile dist` only on explicit request.
- Iterate with `scripts/fast-cargo.sh {check|test|build-dev}` (sccache + mold + nextest) or `cargo check -p <crate>`. Test with `cargo test -p <crate> --lib`. CI uses `--workspace`, which is not the local working command.
- Agent work: **debug only**. `scripts/cargo-mw.sh` refuses `--release`, `--profile release*` and `--profile dist` (explicit override: `UH_ALLOW_RELEASE=1`), and `make check` no longer builds the release (`make check-release` for the pre-merge gate, `release-full` is the only build to distribute).
- Before launching several agents, warm up once, alone: `scripts/fast-cargo.sh warm`. Without it, N agents compile the same cold wave at once (sccache does not deduplicate simultaneous misses).
- For tests and E2E, export a roomy `TMPDIR` (for example `~/.cache/uh-tmp`): a small `/tmp` fills up fast with the kernel's venvs.
- A single `main` branch, a single worktree. Delete each worktree after integrating its commits.
- Do not commit `.md` report files: replayable traces (command + output) go in the conversation and the git history.
- Delivered surface: terminal only (TUI + ACP + MCP). Preserve `--model`, `--append-system-prompt`, `--session-dir` and `--continue`.
- For a fast, isolated correctness+complexity check of ONE function (no project rebuild), use the `isolated-proptest` skill: a standalone scratch crate (`uh-scratch/`, gitignored) with proptest; paste v1 (reference) + v2 (candidate) into `tests/diff.rs`, `cargo test` (~1s) returns equivalence + a complexity verdict.
- Only OpenAI-compatible compatibility is kept (`openai-completions`): the proprietary providers and subscriptions (Claude Code, Antigravity, Codex, Copilot, Prime) are removed. The model catalog is kept.
