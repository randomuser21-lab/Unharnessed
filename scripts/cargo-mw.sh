#!/usr/bin/env bash
# Machine-wide CPU budget for Rust compilations.
#
# Problem: `cargo` takes `nproc` jobs by default (build.jobs). N agents
# started in parallel therefore start N x nproc rustc processes on nproc
# cores. No `--jobs` option caps the machine: it caps a single build. And
# sccache does not deduplicate simultaneous misses of one cold wave: it only
# shares the past (the 2nd build reuses the 1st), not the present (the 2nd
# build redoes the 1st's work at the same time).
#
# This wrapper takes tokens from a pool shared by every process of the
# account, then runs cargo with a `-j` equal to the number of tokens taken.
#
# Usage: scripts/cargo-mw.sh <cargo arguments...>
#   UH_BUILD_CPUS    pool size (default: nproc)
#   UH_BUILD_JOBS    tokens per build (default: pool / 2, min 1)
#   UH_BUILD_TIMEOUT max wait in seconds (default: 900)
#   UH_BUILD_SLOTS   pool root (default: $XDG_CACHE_HOME/uh-build-slots)
set -euo pipefail

cores=$(nproc)
budget=${UH_BUILD_CPUS:-$cores}
jobs=${UH_BUILD_JOBS:-$(( budget / 2 > 0 ? budget / 2 : 1 ))}
timeout=${UH_BUILD_TIMEOUT:-900}

if [ "$jobs" -gt "$budget" ]; then
  jobs=$budget
fi

# Debug only while agents work: the release profile (fat LTO, one codegen
# unit) costs minutes and is useless for iteration. fast-cargo.sh's release
# modes go through here, so they are refused unless explicitly requested.
if [ "${UH_ALLOW_RELEASE:-0}" != "1" ]; then
  blocked=""
  prev=""
  for arg in "$@"; do
    case "$arg" in
      --release|-r) blocked="$arg" ;;
      --profile=release*|--profile=dist) blocked="$arg" ;;
    esac
    if [ "$prev" = "--profile" ]; then
      case "$arg" in
        release*|dist) blocked="--profile $arg" ;;
      esac
    fi
    prev=$arg
  done
  if [ -n "$blocked" ]; then
    echo "cargo-mw: '$blocked' refused: work happens in debug (UH_ALLOW_RELEASE=1 to force)." >&2
    exit 78
  fi
fi

base=${UH_BUILD_SLOTS:-${XDG_CACHE_HOME:-$HOME/.cache}/uh-build-slots}
mkdir -p "$base"
dir="$base/pool-$budget"

# The pool is filled only once, by the process that wins this mkdir:
# refilling it in every process would recreate already-leased tokens and
# double the budget (4 tokens taken for a pool of 2).
if mkdir "$dir" 2>/dev/null; then
  for i in $(seq -w 1 "$budget"); do
    : > "$dir/slot-$i"
  done
fi

# Every token take and restore goes through this lock. Without it, a build
# that wants 2 tokens out of 3 can take one and wait for the second while
# the others do the same: hold-and-wait, guaranteed deadlock.
exec {lockfd}>>"$dir/pool.lock"

# A process still answers `kill -0` when it is a zombie: its token is
# nevertheless free. Read the /proc state so as not to block on a killed build.
alive() {
  local pid=$1 state
  kill -0 "$pid" 2>/dev/null || return 1
  if [ -r "/proc/$pid/stat" ]; then
    state=$(awk '{print $3}' "/proc/$pid/stat" 2>/dev/null || true)
    [ "$state" = "Z" ] && return 1
  fi
  return 0
}

# Return the tokens of a brutally killed build (SIGKILL, OOM). Under lock.
reclaim_locked() {
  local lease lpid
  for lease in "$dir"/held.*; do
    [ -e "$lease" ] || continue
    lpid=${lease##*/held.}
    lpid=${lpid%%.*}
    if ! alive "$lpid"; then
      mv -f "$lease" "$dir/${lease##*.}" 2>/dev/null || true
    fi
  done
}

# Take `jobs` tokens at once, or none. Under lock.
take_locked() {
  local free slot lease
  free=$(find "$dir" -maxdepth 1 -name 'slot-*' | wc -l)
  [ "$free" -ge "$jobs" ] || return 1
  for slot in "$dir"/slot-*; do
    [ "${#held[@]}" -ge "$jobs" ] && break
    [ -e "$slot" ] || continue
    lease="held.$$.${slot##*/}"
    if mv "$slot" "$dir/$lease" 2>/dev/null; then
      held+=("$lease")
    fi
  done
  [ "${#held[@]}" -ge "$jobs" ]
}

held=()
release() {
  local lease
  [ "${#held[@]}" -gt 0 ] || return 0
  flock "$lockfd"
  for lease in "${held[@]}"; do
    [ -n "$lease" ] || continue
    mv -f "$dir/$lease" "$dir/${lease##*.}" 2>/dev/null || true
  done
  held=()
  flock -u "$lockfd"
}
trap release EXIT INT TERM

deadline=$(( SECONDS + timeout ))
while :; do
  flock "$lockfd"
  reclaim_locked
  if take_locked; then
    flock -u "$lockfd"
    break
  fi
  flock -u "$lockfd"
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "cargo-mw: timeout after ${timeout}s waiting for $jobs tokens out of $budget" >&2
    exit 75
  fi
  sleep 0.2
done

# `-j` is accepted only after the subcommand (`cargo check -j 4`), never
# before (`cargo -j 4 check` -> "unexpected argument '-j' found"), and only
# compilation subcommands know it (not `metadata`, `fmt`...).
case "${1:-}" in
  build|check|clippy|test|run|bench|doc|rustc|fix|install) need_jobs=1 ;;
  *) need_jobs=0 ;;
esac

args=()
placed=0
for arg in "$@"; do
  args+=("$arg")
  if [ "$need_jobs" -eq 1 ] && [ "$placed" -eq 0 ] && [[ "$arg" != -* ]]; then
    args+=(-j "$jobs")
    placed=1
  fi
done
if [ "$need_jobs" -eq 1 ] && [ "$placed" -eq 0 ]; then
  args+=(-j "$jobs")
fi

cargo "${args[@]}"
