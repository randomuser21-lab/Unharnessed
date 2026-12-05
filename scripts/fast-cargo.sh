#!/usr/bin/env bash
# Iteration rapide sans toucher aux profils Cargo du dépôt.
# - sccache partage les crates compilées entre le checkout et les worktrees
# - mold accélère le linker final
# - nextest accélère l'exécution des tests (pas la compilation)
# - le mode "release-fast" désactive LTO/codegen-units via l'environnement
#   uniquement : le binaire LIVRÉ reste construit par "release-full".
# - pendant le travail d'agent, tout est en debug : cargo-mw.sh refuse
#   --release / --profile release* / --profile dist (UH_ALLOW_RELEASE=1).
set -euo pipefail

export TMPDIR=/home/lancelot/.cache/uh-tmp
export RUSTC_WRAPPER=/home/lancelot/.local/bin/sccache

# Tous les builds passent par le budget CPU machine-wide : plusieurs agents en
# parallele ne peuvent plus depasser UH_BUILD_CPUS coeurs au total.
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
    # Remplit sccache une seule fois, en série, AVANT de lancer la flotte :
    # sans ça, N agents compilent la même vague froide en même temps, et
    # sccache ne déduplique pas les miss simultanés. À lancer seul.
    exec cargo check --workspace --all-targets -j "$(nproc)" "$@"
    ;;
  release-fast)
    # Validation intermédiaire : même code, profil allégé par variables
    # d'environnement. Ne pas distribuer ce binaire.
    # Refusé pendant le travail d'agent (cargo-mw.sh) : UH_ALLOW_RELEASE=1.
    export CARGO_INCREMENTAL=0
    export CARGO_PROFILE_RELEASE_LTO=off
    export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
    exec "$MW" build --release -p uh-cli "$@"
    ;;
  release-full)
    # Binaire livré : profil release intact (LTO fat, 1 codegen unit).
    # Refusé pendant le travail d'agent (cargo-mw.sh) : UH_ALLOW_RELEASE=1.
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
