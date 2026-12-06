# Agent iteration: debug only. The release build (fat LTO, 1 codegen unit)
# is out of the iteration gate: it costs minutes for a useless result in a
# work loop, and every agent was paying for it in parallel with the others.
check:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo test --workspace

# Pre-merge gate (human): the delivered binary is a full release.
check-release:
	cargo build --release --workspace

# Warm-up: run it alone, once, before starting several agents.
# Without it, N agents compile the same cold wave at the same time and sccache
# can do nothing for them (it shares the past, not simultaneous misses).
warm:
	scripts/fast-cargo.sh warm


# Supply-chain gates — local mirrors of the
# ci.yml workflow jobs. They fail loudly when the tool is missing instead of
# silently skipping the gate.

deny:
	@command -v cargo-deny >/dev/null 2>&1 || { echo "cargo-deny not installed (cargo install cargo-deny --locked)"; exit 1; }
	cargo deny --all-features --workspace check advisories licenses

# Windows cfg-hygiene gate: cross-target check +
# clippy at -D warnings for every crate and test. Fails loudly when the
# target is missing instead of silently skipping the gate.
windows-cross:
	@rustup target list --installed | grep -q x86_64-pc-windows-gnu || { echo "x86_64-pc-windows-gnu target not installed (rustup target add x86_64-pc-windows-gnu)"; exit 1; }
	cargo check --workspace --target x86_64-pc-windows-gnu --all-targets
	cargo clippy --workspace --target x86_64-pc-windows-gnu --all-targets -- -D warnings

# Lints the live workflow files (.github/workflows/).
actionlint:
	@command -v actionlint >/dev/null 2>&1 || { echo "actionlint not installed (see rhysd/actionlint releases)"; exit 1; }
	actionlint .github/workflows/ci.yml .github/workflows/model-additions.yml .github/workflows/terminal-release.yml

.PHONY: check check-release warm deny windows-cross actionlint
