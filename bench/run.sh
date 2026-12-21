#!/bin/sh
# Un passage du banc, dans une VM neuve, en root.
#
# Usage : run.sh <k3s|ruche> [--run N] [--settle S] [--window S] [--out DIR]
#
# Phases : 0. VM nue, avant installation (référence) ;
#          1. plateforme seule (stabilisation puis mesure) ;
#          2. avec n8n + PostgreSQL + web derrière TLS (idem) ;
#          3. démarrage : plateforme et conteneurs arrêtés, puis chronomètre
#             jusqu'à ce que les trois services et la route TLS répondent.
# Sorties : DIR/<plateforme>-{vm,platform,services}-N.csv,
#           DIR/<plateforme>-startup.csv (une ligne par passage),
#           DIR/<plateforme>-journal-N.log (journal de la plateforme).
set -eu
BENCH=$(cd "$(dirname "$0")" && pwd)
export BENCH
PLAT=${1:-}
case "$PLAT" in k3s|ruche) shift ;; *) sed -n '2,13p' "$0"; exit 2 ;; esac
RUN=1; SETTLE=300; WINDOW=600; OUT=/root/results
while [ $# -gt 0 ]; do
  case "$1" in
    --run) RUN=$2; shift 2 ;;
    --settle) SETTLE=$2; shift 2 ;;
    --window) WINDOW=$2; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    *) echo "option inconnue : $1" >&2; exit 2 ;;
  esac
done
. "$BENCH/lib.sh"
. "$BENCH/$PLAT/platform.sh"
mkdir -p "$OUT"
SERVICES=/run/bench-services
# Journal de la plateforme gardé avec les résultats, même en cas d'échec.
trap 'platform_logs > "$OUT/$PLAT-journal-$RUN.log" 2>&1 || true' EXIT

measure_phase() {
  log "$1 : stabilisation $SETTLE s"
  sleep "$SETTLE"
  if [ "$1" = services ]; then services_cgroups > "$SERVICES"; else : > "$SERVICES"; fi
  log "$1 : mesure $WINDOW s ($(wc -l < "$SERVICES") cgroups de services)"
  measure sample --services "$SERVICES" --interval 5 --duration "$WINDOW" \
    > "$OUT/$PLAT-$1-$RUN.csv"
}

measure_phase vm
log "installation de $PLAT"
platform_install
platform_start
wait_until 900 platform_ready
measure_phase platform

log "déploiement des services"
services_deploy
# Premier tirage des images compris (k3s met jusqu'à 45 min sans KVM pour n8n).
wait_until 5400 services_ready
platform_quiesce
measure_phase services

log "démarrage : arrêt complet puis chronomètre"
platform_stop
t0=$(now)
platform_start
wait_until 2400 services_ready
[ -f "$OUT/$PLAT-startup.csv" ] || echo "run,secondes" > "$OUT/$PLAT-startup.csv"
echo "$RUN,$(elapsed "$t0")" >> "$OUT/$PLAT-startup.csv"
log "terminé : $OUT"
