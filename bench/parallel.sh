#!/bin/sh
# Passages du banc en parallèle : une VM neuve par passage, au plus <vm>
# VM à la fois. Chaque VM prend 2 vCPU et 4 Go : sur l'hôte, gardez au moins
# 2 cœurs et 4 Go libres en plus (vm ≤ (cœurs − 2) / 2 et vm ≤ (Go − 4) / 4).
# Les mesures au repos ne bougent pas tant que l'hôte n'est pas saturé ; les
# temps de déploiement, eux, partagent le réseau et le disque de l'hôte.
#
# Usage : bench/parallel.sh <vm> [--runs N] [--merge] [plateformes…]  (défaut : ruche k3s)
# --merge : ne lance rien, refait seulement la fusion des passages déjà faits.
# Relancer une plateforme refait ses passages sans toucher aux autres.
# Mêmes variables que qemu.sh ; RUCHE_BENCH_DIR sert de base aux dossiers de
# chaque VM. Résultats fusionnés dans RUCHE_BENCH_OUT (défaut
# bench/results/<date du lancement>), journaux dans <OUT>/parallel/.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
VMS=${1:?usage : bench/parallel.sh <vm> [--runs N] [--merge] [plateformes…]}; shift
RUNS=5; MERGE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --runs) RUNS=$2; shift 2 ;;
    --merge) MERGE=1; shift ;;
    *) break ;;
  esac
done
PLATS=${*:-ruche k3s}
BASE=${RUCHE_BENCH_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ruche-bench}
export RUCHE_BENCH_IMAGE=${RUCHE_BENCH_IMAGE:-$BASE/noble.img}
OUT=${RUCHE_BENCH_OUT:-$ROOT/bench/results/$(date +%Y-%m-%d)}
mkdir -p "$OUT/parallel"
if [ "$MERGE" = 0 ]; then
cargo build -q --release --target x86_64-unknown-linux-musl -p ruche -p measure --manifest-path "$ROOT/Cargo.toml"

i=0
for p in $PLATS; do
  n=1
  while [ "$n" -le "$RUNS" ]; do
    echo "$p $n $((2300 + i))"
    i=$((i + 1)); n=$((n + 1))
  done
done | xargs -P "$VMS" -L 1 sh -c '
  base=$1 out=$2 root=$3 p=$4 n=$5 port=$6
  echo "début : $p passage $n"
  rm -rf "$out/parallel/$p-$n" "$base/vm-$p-$n"
  if RUCHE_BENCH_DIR="$base/vm-$p-$n" RUCHE_BENCH_PORT=$port RUCHE_BENCH_OUT="$out/parallel/$p-$n" \
      "$root/bench/qemu.sh" "$p" --runs 1 --from "$n" > "$out/parallel/$p-$n.log" 2>&1; then
    echo "fin : $p passage $n"
  else
    echo "ÉCHEC : $p passage $n (voir $out/parallel/$p-$n.log)"
  fi
' _ "$BASE" "$OUT" "$ROOT" || true
fi

# Fusion : un CSV de démarrage par plateforme, le reste copié tel quel.
failed=0
for p in $PLATS; do
  rm -f "$OUT/$p-startup.csv"
  n=1
  while [ "$n" -le "$RUNS" ]; do
    d=$OUT/parallel/$p-$n
    if [ -f "$d/$p-startup.csv" ]; then
      for f in "$d"/*; do
        case "$f" in
          *-startup.csv)
            dst=$OUT/$(basename "$f")
            [ -f "$dst" ] || head -n 1 "$f" > "$dst"
            tail -n +2 "$f" >> "$dst" ;;
          *) cp "$f" "$OUT/" ;;
        esac
      done
    else
      failed=$((failed + 1))
    fi
    n=$((n + 1))
  done
done
echo "résultats : $OUT (puis : cargo run -q -p measure -- summarize $OUT)"
[ "$failed" -eq 0 ] || { echo "$failed passage(s) sans résultat" >&2; exit 1; }
