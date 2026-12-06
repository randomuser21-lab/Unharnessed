#!/usr/bin/env bash
# Fast iteration without touching the repository's Cargo profiles.
# - sccache shares compiled crates between the checkout and the worktrees
# - mold speeds up the final linker
# - nextest speeds up test execution (not compilation)
# - "release-fast" mode disables LTO/codegen-units via the environment
#   only: the DELIVERED binary is still built by "release-full".
# - during agent work everything is debug: cargo-mw.sh rejects
#   --release / --profile release* / --profile dist (UH_ALLOW_RELEASE=1).
set -euo pipefail

export TMPDIR=${TMPDIR:-/tmp}
export RUSTC_WRAPPER=${RUSTC_WRAPPER:-}

# All builds go through the machine-wide CPU budget: several agents in
# parallel can no longer exceed UH_BUILD_CPUS cores in total.
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
MW="$HERE/cargo-mw.sh"

MODE=${1:-check}
shift || true

case "$MODE" in
  check)
    exec "$MW" check --workspace "$@"
    ;;
  test)
    exec "$MW" nextest run "$@"
    ;;
  build-dev)
    exec "$MW" build -p uh-cli "$@"
    ;;
  warm)
    # Fills sccache once, serially, BEFORE launching the fleet:
    # without it, N agents compile the same cold wave at the same time, and
    # sccache does not deduplicate simultaneous misses. Run it alone.
    exec cargo check --workspace --all-targets -j "$(nproc)" "$@"
    ;;
  release-fast)
    # Intermediate validation: same code, lighter profile via environment
    # variables. Do not distribute this binary.
    # Rejected during agent work (cargo-mw.sh): UH_ALLOW_RELEASE=1.
    export CARGO_INCREMENTAL=0
    export CARGO_PROFILE_RELEASE_LTO=off
    export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
    exec "$MW" build --release -p uh-cli "$@"
    ;;
  release-full)
    # Delivered binary: release profile intact (fat LTO, 1 codegen unit).
    # Rejected during agent work (cargo-mw.sh): UH_ALLOW_RELEASE=1.
    unset CARGO_PROFILE_RELEASE_LTO CARGO_PROFILE_RELEASE_CODEGEN_UNITS
    export CARGO_INCREMENTAL=0
    exec "$MW" build --release -p uh-cli "$@"
    ;;
  stats)
    sccache --show-stats
    ;;
  *)
    echo "usage: $0 {check|test|build-dev|warm|release-fast|release-full|stats} [args...]" >&2
    exit 2
    ;;
esac
