- Never write unit tests just to cover code you just wrote.
- Verify with E2E tests on the real binary, and keep a replayable trace (command + output).
- Never modify an existing test to make it pass: fix the code.
- If you must test an isolated piece, first list how it can fail, then code.
- No E2E for a purely visual change (CSS, text): the user verifies with F5.
- A unit test is still welcome for pure logic with many cases (parser, formatting), as long as its cases come from this failure list and not from the code.

## Specifics of this fork (terminal-only)

- **Compile with Forge, not plain cargo.** Forge (https://github.com/0xtlt/forge) is a drop-in `rustc` codegen backend + Cargo wrapper (no LLVM) installed **globally** in `~/.forge`, on `PATH` via `~/.bashrc`. Run the usual Cargo commands through it: `forge check -p <crate>`, `forge build -p uh-cli`, `forge test --fast` (parallel, nextest-style), `forge clippy`, `forge run`, ... Same `Cargo.toml`/`Cargo.lock`/workspaces; compiled crates are shared across checkouts through the content-addressed store `~/.forge/store`. The previous sccache + mold pipeline is **retired** and its caches were deleted — do not reintroduce it.
- Cargo profiles are unchanged: `[profile.release]` is the shipping binary's profile — full LTO, a single codegen unit, **zero debug data** — and must not be modified. `[profile.dev]` is for fast iteration. `forge build --release` only on explicit request.
- **Updating/recompiling Forge** (upstream `main` moves often): `~/forge-src/update-forge.sh` does `git pull` → release-++ rebuild (fat LTO, 1 codegen-unit, via env vars, repo `Cargo.toml` untouched) → `forge setup` → `forge doctor`. Use `~/forge-src/update-forge.sh --check` to compare local vs upstream without building. Forge is developed against the pinned `nightly-2026-11-13` (components `rustc-dev`, `llvm-tools`, `rust-src`, auto-installed by rustup).
- Toolchain note: this project pins `1.98.1` in `rust-toolchain.toml`, but `forge` builds with its own pinned `nightly-2026-11-13`; `forge doctor` warns about this and it is expected. Use `forge +1.98.1 ...` only when you specifically need the project's toolchain (LLVM path).
- For tests and E2E, export a roomy `TMPDIR` (for example `~/.cache/uh-tmp`): a small `/tmp` fills up fast with the kernel's venvs.
- A single `main` branch, a single worktree. Delete each worktree after integrating its commits.
- **Never use `git stash` while more than one worktree is live**: the stash stack is per repository, not per worktree, so a `git stash pop` in one checkout can take another checkout's work. To prove a test fails before a fix, copy the files to `/tmp` and `git checkout --` them, or use `git stash create` (returns a sha, leaves the stack alone) and `git apply` it.
- Do not commit `.md` report files: replayable traces (command + output) go in the conversation and the git history.
- Delivered surface: terminal only (TUI + ACP + MCP). Preserve `--model`, `--append-system-prompt`, `--session-dir` and `--continue`.
- For a fast, isolated correctness+complexity check of ONE function (no project rebuild), use the `isolated-proptest` skill: a standalone scratch crate (`uh-scratch/`, gitignored) with proptest; paste v1 (reference) + v2 (candidate) into `tests/diff.rs`, `cargo test` (~1s) returns equivalence + a complexity verdict.
- Only OpenAI-compatible compatibility is kept (`openai-completions`): the proprietary providers and subscriptions (Claude Code, Antigravity, Codex, Copilot, Prime) are removed. The generated model catalog is gone — only user `models.json` entries exist (the external MCP service catalog was likewise removed; local MCP server config remains). Auth is API-key only (stored key, environment, or `models.json`; no OAuth/browser login flows, no credential refresh — an expired or stale key resolves as unavailable). Windows support is abandoned: the repo is Unix-only (the remaining Windows platform code goes in the Unix-only wave).
