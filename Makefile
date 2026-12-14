# Agent iteration: debug only. The release build (fat LTO, 1 codegen unit)
# is out of the iteration gate: it costs minutes for a useless result in a
# work loop, and every agent was paying for it in parallel with the others.
check:
	forge fmt --all --check
	forge clippy --workspace --all-targets -- -D warnings
	forge test --workspace

# Python runtime tests (unharnessed-runtime/test/): offline, with a roomy
# TMPDIR because the kernel tests create venvs and sockets. Kept out of
# `check` on purpose: it is a separate toolchain and a slower loop.
PYTHON_TMPDIR ?= $(HOME)/.cache/uh-tmp

check-python:
	mkdir -p $(PYTHON_TMPDIR)
	cd unharnessed-runtime && TMPDIR=$(PYTHON_TMPDIR) uv run --offline --frozen python -m unittest discover -s test -p 'test_*.py'

# Pre-merge gate (human): the delivered binary is a full release.
check-release:
	forge build --release --workspace

# Supply-chain gates — local mirrors of the
# ci.yml workflow jobs. They fail loudly when the tool is missing instead of
# silently skipping the gate.

deny:
	@command -v cargo-deny >/dev/null 2>&1 || { echo "cargo-deny not installed (cargo install cargo-deny --locked)"; exit 1; }
	forge deny --all-features --workspace check advisories licenses

# Lints the live workflow files (.github/workflows/).
actionlint:
	@command -v actionlint >/dev/null 2>&1 || { echo "actionlint not installed (see rhysd/actionlint releases)"; exit 1; }
	actionlint .github/workflows/

.PHONY: check check-python check-release deny actionlint
