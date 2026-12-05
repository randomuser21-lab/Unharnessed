#!/usr/bin/env bash
# Budget CPU machine-wide pour les compilations Rust.
#
# Probleme : `cargo` prend `nproc` jobs par defaut (build.jobs). N agents
# lances en parallele demarrent donc N x nproc processus rustc sur nproc
# coeurs. Aucune option `--jobs` ne plafonne la machine : elle ne plafonne
# qu'un seul build. Et sccache ne deduplique pas les miss simultanes d'une
# meme vague froide : il ne partage que le passe (le 2e build reutilise le
# 1er), pas le present (le 2e build refait le travail du 1er en meme temps).
#
# Ce wrapper prend des jetons dans un pool partage par tous les process du
# compte, puis lance cargo avec un `-j` egal au nombre de jetons obtenus.
#
# Usage : scripts/cargo-mw.sh <arguments cargo...>
#   UH_BUILD_CPUS    taille du pool (defaut : nproc)
#   UH_BUILD_JOBS    jetons par build (defaut : pool / 2, min 1)
#   UH_BUILD_TIMEOUT attente max en secondes (defaut : 900)
#   UH_BUILD_SLOTS   racine du pool (defaut : $XDG_CACHE_HOME/uh-build-slots)
set -euo pipefail

cores=$(nproc)
budget=${UH_BUILD_CPUS:-$cores}
jobs=${UH_BUILD_JOBS:-$(( budget / 2 > 0 ? budget / 2 : 1 ))}
timeout=${UH_BUILD_TIMEOUT:-900}

if [ "$jobs" -gt "$budget" ]; then
  jobs=$budget
fi

# Debug uniquement pendant le travail : le profil release (LTO fat, 1 codegen
# unit) coute des minutes et ne sert a rien en iteration. Les modes release de
# fast-cargo.sh passent par ici, ils sont donc refuses sauf demande explicite.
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
    echo "cargo-mw: '$blocked' refuse : le travail se fait en debug (UH_ALLOW_RELEASE=1 pour forcer)." >&2
    exit 78
  fi
fi

base=${UH_BUILD_SLOTS:-${XDG_CACHE_HOME:-$HOME/.cache}/uh-build-slots}
mkdir -p "$base"
dir="$base/pool-$budget"

# Le pool n'est rempli qu'une seule fois, par le process qui gagne ce mkdir :
# refaire le plein dans chaque process recreerait les jetons deja loues et
# doublerait le budget (4 jetons pris pour un pool de 2).
if mkdir "$dir" 2>/dev/null; then
  for i in $(seq -w 1 "$budget"); do
    : > "$dir/slot-$i"
  done
fi

# Toutes les prises et restaurations de jetons passent par ce verrou. Sans
# lui, un build qui veut 2 jetons sur 3 peut en prendre un et attendre le
# second pendant que les autres font pareil : hold-and-wait, deadlock garanti.
exec {lockfd}>>"$dir/pool.lock"

# Un process repond encore a `kill -0` quand il est zombie : son jeton est
# pourtant libre. Lire l'etat /proc pour ne pas bloquer sur un build tue.
alive() {
  local pid=$1 state
  kill -0 "$pid" 2>/dev/null || return 1
  if [ -r "/proc/$pid/stat" ]; then
    state=$(awk '{print $3}' "/proc/$pid/stat" 2>/dev/null || true)
    [ "$state" = "Z" ] && return 1
  fi
  return 0
}

# Rendre les jetons d'un build tue brutalement (SIGKILL, OOM). Sous verrou.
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

# Prendre `jobs` jetons d'un coup, ou aucun. Sous verrou.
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
    echo "cargo-mw: timeout apres ${timeout}s en attendant $jobs jetons sur $budget" >&2
    exit 75
  fi
  sleep 0.2
done

# `-j` n'est accepte qu'apres la sous-commande (`cargo check -j 4`), jamais
# avant (`cargo -j 4 check` -> "unexpected argument '-j' found"), et seules
# les sous-commandes de compilation le connaissent (pas `metadata`, `fmt`...).
case "${1:-}" in
  build|check|clippy|test|nextest|run|bench|doc|rustc|fix|install) need_jobs=1 ;;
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
