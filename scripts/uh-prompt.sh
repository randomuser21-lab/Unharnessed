#!/bin/sh
# Send one prompt to the LOCAL DEBUG binary, without installing anything.
#
#   scripts/uh-prompt.sh "explore the project using parallel tool use"
#   scripts/uh-prompt.sh --mode json "summarize the kernel"
#   cargo p "explore the project using parallel tool use"   # see .cargo/config.toml
#
# UNHARNESSED_BIN overrides the binary; TMPDIR defaults to the project cache.
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
: "${TMPDIR:=/home/lancelot/.cache/uh-tmp}"
export TMPDIR
mkdir -p "$TMPDIR"

bin=${UNHARNESSED_BIN:-$root/target/debug/unharnessed}
if [ ! -x "$bin" ]; then
  printf '%s\n' "no debug binary at $bin — run: cargo build -p uh-cli" >&2
  exit 1
fi

exec "$bin" -p "$@"
